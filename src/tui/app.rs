// app state + key handling — Task 3

use crate::model::proto::Intent;
use crate::model::{Column, ColumnId, Task, TaskId};
use crate::tui::client::Snapshot;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui_textarea::{CursorMove, TextArea, WrapMode};

/// What is off about this TUI's binary or the daemon it talks to, or None.
///
/// Reports, never prescribes: the daemon may be on another machine, so the TUI
/// can't know what restarting it would take, and a daemon that can restart
/// itself already does (see `controller::server::watch_for_upgrade`).
pub fn version_warning(
    own: &str,
    own_replaced: bool,
    daemon: Option<&crate::model::proto::DaemonInfo>,
) -> Option<String> {
    let mut facts = Vec::new();
    match daemon {
        None => facts.push(format!("daemon does not report its version (older than this TUI, v{own})")),
        Some(d) => {
            if let Some(problem) = &d.problem {
                facts.push(format!("daemon v{}: {problem}", d.version));
            }
            if d.version != own {
                facts.push(format!("daemon is v{}, this TUI is v{own}", d.version));
            }
        }
    }
    if own_replaced {
        facts.push(format!("this TUI's binary was replaced; it is still running v{own}"));
    }
    (!facts.is_empty()).then(|| facts.join(" · "))
}

/// Build a modal text editor seeded with `lines`. Clears `ratatui-textarea`'s
/// default cursor-line style (which otherwise underlines the whole cursor line)
/// and soft-wraps long lines at word boundaries so text stays inside the box
/// instead of scrolling off the right edge.
fn new_editor(lines: Vec<String>) -> TextArea<'static> {
    let mut ta = TextArea::new(lines);
    ta.set_cursor_line_style(Style::default());
    ta.set_wrap_mode(WrapMode::WordOrGlyph);
    ta
}

/// The result of handling a key: nothing, quit the loop, or send an intent.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    None,
    Quit,
    Send(Intent),
    /// Open the named tmux session in the embedded terminal popup.
    OpenTerminal(String),
    /// Attach to the named tmux session full-screen (suspending the TUI).
    AttachFullscreen(String),
    /// Bring a killed agent back and then open it. The relaunch has to land
    /// before there is anything to attach to, so the run loop sends the resume
    /// intent first and opens the session once it succeeds. `fullscreen` carries
    /// which way the operator asked to open it.
    ResumeAndOpen { task: TaskId, fullscreen: bool },
}

/// The current input mode of the app.
#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    Normal,
    AddTask,
    EditTask,
    Search,
    Help,
    Detail,
    /// Multi-line editor for the selected task's long-form description.
    EditDescription,
    /// The embedded terminal popup is open; key input is routed to the PTY.
    Terminal,
}

/// Pure TUI state: holds the latest snapshot, the cursor (column/row), the
/// input mode, and any in-progress text input. No terminal or I/O.
pub struct App {
    snapshot: Snapshot,
    /// The cursor. A selection is a *task*, not a slot, so a card stays selected
    /// wherever the board moves it — including the move the operator just asked
    /// for with `H`/`L`/`K`/`J`, which lands only when the snapshot comes back.
    selected: Option<TaskId>,
    /// Historical, never truth: where the cursor last resolved to. Read only when
    /// `selected` can't be found in the current snapshot — an empty column, or a
    /// card the filter hides or archiving removed. Every live answer re-derives
    /// from `selected` instead; see `selected_col`/`selected_row`.
    last_col: usize,
    /// Historical, and the sticky row *intent*: only `j`/`k` rewrite it, so
    /// hopping through a short column and back doesn't erode the row the operator
    /// asked for. The row actually on screen is `selected_row`.
    last_row: usize,
    mode: Mode,
    filter: String,
    editing: Option<TaskId>,
    /// The active multi-line text editor, shared by the add-task, edit-task, and
    /// edit-description modals (only one is open at a time).
    editor: Option<TextArea<'static>>,
    /// Content the open description editor was seeded from — the optimistic-
    /// concurrency base sent with the edit so the controller can detect a
    /// concurrent write. `None` when the task had no description file.
    desc_base: Option<String>,
    pub status: Option<String>,
    /// Standing warning about versions or binaries, re-derived on every
    /// snapshot. Unlike `status` it isn't overwritten by the next action.
    warning: Option<String>,
    /// Render-tick counter driving the `Working` spinner animation.
    tick: u64,
}

impl App {
    pub fn new(snapshot: Snapshot) -> Self {
        let mut app = Self {
            snapshot,
            selected: None,
            last_col: 0,
            last_row: 0,
            mode: Mode::Normal,
            filter: String::new(),
            editing: None,
            editor: None,
            desc_base: None,
            status: None,
            warning: None,
            tick: 0,
        };
        app.refresh_warning();
        app.sync();
        app
    }

    /// The current spinner tick; the renderer indexes its frame table with this.
    pub fn spinner_tick(&self) -> u64 {
        self.tick
    }

    /// Advance the spinner by one frame. Called on the render-loop's animation tick.
    pub fn advance_spinner(&mut self) {
        self.tick = self.tick.wrapping_add(1);
    }

    /// True when at least one worker is actively working — i.e. there's a spinner
    /// on screen and the render loop should keep ticking. When false the loop can
    /// idle until a real event arrives.
    pub fn any_working(&self) -> bool {
        self.snapshot
            .sessions
            .iter()
            .any(|s| s.phase == crate::model::AgentPhase::Working)
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    pub fn set_snapshot(&mut self, s: Snapshot) {
        self.snapshot = s;
        self.refresh_warning();
        self.sync();
    }

    /// The standing warning line, if anything about versions is off.
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    fn refresh_warning(&mut self) {
        let own_replaced = crate::exe::self_exe().is_err();
        self.warning =
            version_warning(env!("CARGO_PKG_VERSION"), own_replaced, self.snapshot.daemon.as_ref());
    }

    pub fn mode(&self) -> &Mode {
        &self.mode
    }

    /// The open modal editor widget, for rendering. `None` unless an add/edit/
    /// edit-description modal is active.
    pub fn editor(&self) -> Option<&TextArea<'static>> {
        self.editor.as_ref()
    }

    /// The current text of the open modal editor (lines rejoined). `None` when
    /// no editor is open.
    pub fn editor_text(&self) -> Option<String> {
        self.editor.as_ref().map(|e| e.lines().join("\n"))
    }

    /// Where the selected task currently sits, or `None` when it isn't on the
    /// visible board. The single derivation everything else about the cursor is
    /// built from.
    fn resolved(&self) -> Option<(usize, usize)> {
        let task = self.selected?;
        (0..self.columns().len())
            .find_map(|col| self.visible_cards(col).iter().position(|t| *t == task).map(|row| (col, row)))
    }

    pub fn selected_col(&self) -> usize {
        match self.resolved() {
            Some((col, _)) => col,
            None => self.last_col.min(self.columns().len().saturating_sub(1)),
        }
    }

    pub fn selected_row(&self) -> usize {
        match self.resolved() {
            Some((_, row)) => row,
            None => {
                let n = self.visible_cards(self.selected_col()).len();
                if n == 0 { 0 } else { self.last_row.min(n - 1) }
            }
        }
    }

    pub fn columns(&self) -> &[Column] {
        self.snapshot.board.columns()
    }

    fn column_ids(&self) -> Vec<ColumnId> {
        self.columns().iter().map(|c| c.id.clone()).collect()
    }

    pub fn column_cards(&self, col: usize) -> Vec<TaskId> {
        match self.columns().get(col) {
            Some(c) => self.snapshot.board.cards().get(&c.id).cloned().unwrap_or_default(),
            None => Vec::new(),
        }
    }

    pub fn session_for(&self, task: TaskId) -> Option<&crate::model::proto::SessionView> {
        self.snapshot().sessions.iter().find(|s| s.task == task)
    }

    /// The task a terminal session belongs to. The popup only knows the terminal
    /// session name, so acting on the task behind it needs this reverse lookup.
    pub fn task_for_session(&self, session_name: &str) -> Option<TaskId> {
        self.snapshot()
            .sessions
            .iter()
            .find(|s| s.session_name == session_name)
            .map(|s| s.task)
    }

    /// Whether `task` has a session blocked on a human that can still be attached
    /// to. An `Interrupted` agent is not blocked — it is gone, and reviving it is
    /// `t`'s job, not something navigation should do behind the operator's back.
    fn is_blocked(&self, task: TaskId) -> bool {
        self.session_for(task)
            .is_some_and(|s| s.phase.needs_human_input() && !s.session_name.is_empty())
    }

    /// The next (`dir` = 1) or previous (`dir` = -1) blocked task in board order,
    /// starting from `from` and wrapping. `None` when no *other* task is blocked.
    /// Ordering follows the visible board, so a search filter narrows the cycle.
    pub fn blocked_after(&self, from: TaskId, dir: isize) -> Option<TaskId> {
        let order: Vec<TaskId> =
            (0..self.columns().len()).flat_map(|col| self.visible_cards(col)).collect();
        let n = order.len() as isize;
        if n == 0 {
            return None;
        }
        // A `from` the filter hides has no place in the cycle, so start at the
        // near end of the board rather than skipping a card that belongs in it.
        let (start, steps) = match order.iter().position(|t| *t == from) {
            Some(p) => (p as isize, 1..n),
            None => (0, 0..n),
        };
        steps
            .map(|step| order[(start + step * dir).rem_euclid(n) as usize])
            .find(|t| self.is_blocked(*t))
    }

    /// The current filter text (active when in `Search` mode or non-empty).
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Look up a task's title from the snapshot by its id.
    fn task_title(&self, id: TaskId) -> Option<String> {
        let name = id.to_string();
        self.snapshot
            .tasks
            .iter()
            .find(|t| t.metadata.name == name)
            .map(|t| t.spec.title.clone())
    }

    /// The combined `title\n\nsummary` text for a task, used to seed the edit
    /// box. Mirrors the controller's parse: title, blank line, then summary —
    /// the blank line and summary are omitted when the summary is empty.
    fn task_combined_text(&self, id: TaskId) -> Option<String> {
        let name = id.to_string();
        self.snapshot.tasks.iter().find(|t| t.metadata.name == name).map(|t| {
            if t.spec.summary.is_empty() {
                t.spec.title.clone()
            } else {
                format!("{}\n\n{}", t.spec.title, t.spec.summary)
            }
        })
    }

    /// Cards in a column after applying the case-insensitive title filter.
    /// An empty filter returns every card (identical to `column_cards`).
    pub fn visible_cards(&self, col: usize) -> Vec<TaskId> {
        let all = self.column_cards(col);
        if self.filter.is_empty() {
            return all;
        }
        let needle = self.filter.to_lowercase();
        all.into_iter()
            .filter(|t| {
                self.task_title(*t)
                    .map(|title| title.to_lowercase().contains(&needle))
                    .unwrap_or(false)
            })
            .collect()
    }

    pub fn selected_task(&self) -> Option<TaskId> {
        self.resolved().and(self.selected)
    }

    /// Move the cursor onto `task`, wherever it sits on the board. Used after a
    /// create so the new card is selected and `c` hands it off without any
    /// navigation. A no-op when the active filter hides the card — silently
    /// dropping the filter would be more surprising than leaving the cursor put.
    pub fn select_task(&mut self, task: TaskId) {
        for col in 0..self.columns().len() {
            if let Some(row) = self.visible_cards(col).iter().position(|t| *t == task) {
                self.selected = Some(task);
                self.last_col = col;
                self.last_row = row;
                return;
            }
        }
    }

    /// The currently selected task's full record, looked up from the snapshot.
    pub fn detail_task(&self) -> Option<&Task> {
        let id = self.selected_task()?;
        let name = id.to_string();
        self.snapshot.tasks.iter().find(|t| t.metadata.name == name)
    }

    /// The currently selected task's long-form description, if it has one.
    pub fn detail_description(&self) -> Option<&str> {
        let id = self.selected_task()?;
        self.snapshot.descriptions.get(&id).map(String::as_str)
    }

    /// What `c` is about to do to `task`, phrased from the phase the board
    /// already shows. The controller converges rather than refusing, so without
    /// this a `c` on the wrong card looks like it did nothing.
    fn handoff_status(&self, task: TaskId) -> String {
        match self.session_for(task).map(|s| s.phase) {
            None => format!("handing off {task}"),
            Some(crate::model::AgentPhase::Interrupted) => format!("resuming {task}"),
            Some(_) => format!("{task} is already running"),
        }
    }

    /// Open the selected task's worker session. An interrupted agent — one a
    /// crash or shutdown killed — has no terminal session left to attach to, so
    /// opening it resumes it first; the caller attaches once the relaunch lands.
    /// A running agent is attached to directly, never resumed, so opening a
    /// session can't put two agents on one task.
    fn open_session(&self, fullscreen: bool) -> Action {
        let Some(task) = self.selected_task() else { return Action::None };
        let Some(session) = self.session_for(task) else { return Action::None };
        if session.phase == crate::model::AgentPhase::Interrupted {
            return Action::ResumeAndOpen { task, fullscreen };
        }
        let name = session.session_name.clone();
        if fullscreen { Action::AttachFullscreen(name) } else { Action::OpenTerminal(name) }
    }

    /// Refresh the history fields after the board or the filter changed, and
    /// re-home the cursor when the selected task is no longer visible — archived,
    /// filtered out, or never set. A column the cursor sits on with nothing
    /// highlighted is dead space, so any card that appears there is adopted.
    fn sync(&mut self) {
        if let Some((col, _)) = self.resolved() {
            self.last_col = col;
            return;
        }
        self.park_on(self.selected_col());
    }

    /// Put the cursor in `col`, selecting the card at the remembered row intent.
    /// An empty column leaves nothing selected: there is no id to hold, so the
    /// cursor points at the column itself and `a` still creates into it.
    fn park_on(&mut self, col: usize) {
        self.last_col = col;
        let cards = self.visible_cards(col);
        self.selected = cards.get(self.last_row.min(cards.len().saturating_sub(1))).copied();
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        match self.mode {
            Mode::Normal => self.on_normal(key),
            Mode::AddTask => self.on_add(key),
            Mode::EditTask => self.on_edit(key),
            Mode::Search => self.on_search(key),
            Mode::Detail => self.on_detail(key),
            Mode::EditDescription => self.on_edit_description(key),
            Mode::Help => {
                self.mode = Mode::Normal;
                Action::None
            }
            // Terminal input is routed straight to the PTY by the run loop, so
            // it never reaches `on_key`; handled here only for exhaustiveness.
            Mode::Terminal => Action::None,
        }
    }

    /// Insert pasted text into whatever is taking input. A paste is never a
    /// submit, so the multi-line modals keep the line breaks and stay open;
    /// the single-line filter flattens them.
    pub fn on_paste(&mut self, text: &str) {
        match self.mode {
            Mode::AddTask | Mode::EditTask | Mode::EditDescription => {
                if let Some(e) = self.editor.as_mut() {
                    e.insert_str(text);
                }
            }
            Mode::Search => {
                self.filter.push_str(&text.replace(['\n', '\r'], " "));
                self.sync();
            }
            _ => {}
        }
    }

    /// Enter terminal-popup mode (the run loop owns the live `TermSession`).
    pub fn enter_terminal(&mut self) {
        self.mode = Mode::Terminal;
    }

    /// Leave terminal-popup mode and return to the board.
    pub fn exit_terminal(&mut self) {
        self.mode = Mode::Normal;
    }

    fn on_detail(&mut self, key: KeyEvent) -> Action {
        match key.code {
            // Open the multi-line editor on the task's long-form description.
            KeyCode::Char('e') => self.open_description_editor(),
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                self.mode = Mode::Normal;
            }
            _ => {}
        }
        Action::None
    }

    /// Enter `EditDescription` mode, seeding the editor from the selected task's
    /// current description and recording that content as the concurrency base.
    fn open_description_editor(&mut self) {
        let Some(task) = self.selected_task() else { return };
        let base = self.detail_description().map(str::to_string);
        // Seed the buffer faithfully: split on '\n' so a trailing newline shows
        // as a final empty line and the text round-trips exactly. An absent
        // description starts as a single empty line.
        let lines: Vec<String> = match &base {
            Some(s) => s.split('\n').map(str::to_string).collect(),
            None => vec![String::new()],
        };
        let mut editor = new_editor(lines);
        // Start editing where the text ends, not at the top.
        editor.move_cursor(CursorMove::Bottom);
        editor.move_cursor(CursorMove::End);
        self.editor = Some(editor);
        self.desc_base = base;
        self.editing = Some(task);
        self.mode = Mode::EditDescription;
    }

    /// Handle a rejected description write: the file changed under us. Keep the
    /// user's buffer, rebase the concurrency base onto the now-current content so
    /// a second `Enter` overwrites it deliberately, and warn.
    pub fn on_description_conflict(&mut self, current: Option<String>) {
        self.desc_base = current;
        self.status =
            Some("description changed on disk — Enter again to overwrite, Esc to discard".into());
    }

    fn on_edit_description(&mut self, key: KeyEvent) -> Action {
        // Enter commits; the editor stays open until the run loop learns the
        // write's fate, so a conflict can restore the buffer.
        if Self::is_submit(&key) {
            let Some(task) = self.editing else { return Action::None };
            let description = self.editor_text().unwrap_or_default();
            return Action::Send(Intent::EditDescription {
                task,
                base: self.desc_base.clone(),
                description,
            });
        }
        match key.code {
            KeyCode::Esc => {
                self.close_editor();
                Action::None
            }
            _ => {
                if let Some(e) = self.editor.as_mut() {
                    Self::feed(e, key);
                }
                Action::None
            }
        }
    }

    fn on_normal(&mut self, key: KeyEvent) -> Action {
        // A status message shows in the footer until the next key on the board;
        // anything this key does may set a fresh one.
        self.status = None;
        match key.code {
            KeyCode::Char('q') => Action::Quit,
            KeyCode::Char('h') => {
                self.step_col(-1);
                Action::None
            }
            KeyCode::Char('l') => {
                self.step_col(1);
                Action::None
            }
            KeyCode::Char('j') => {
                self.step_row(1);
                Action::None
            }
            KeyCode::Char('k') => {
                self.step_row(-1);
                Action::None
            }
            KeyCode::Char('H') => self.move_card(-1),
            KeyCode::Char('L') => self.move_card(1),
            KeyCode::Char('K') => self.reorder(-1),
            KeyCode::Char('J') => self.reorder(1),
            KeyCode::Char('d') => match self.selected_task() {
                Some(t) => Action::Send(Intent::ArchiveTask { task: t }),
                None => Action::None,
            },
            KeyCode::Char('c') => {
                if let Some(t) = self.selected_task() {
                    self.status = Some(self.handoff_status(t));
                    return Action::Send(Intent::Handoff { task: t, worker: "claude".into() });
                }
                Action::None
            }
            KeyCode::Char('t') => self.open_session(false),
            KeyCode::Char('T') => self.open_session(true),
            KeyCode::Char('a') => {
                self.editor = Some(new_editor(vec![String::new()]));
                self.editing = None;
                self.mode = Mode::AddTask;
                Action::None
            }
            KeyCode::Char('e') => {
                if let Some(t) = self.selected_task() {
                    let seed = self.task_combined_text(t).unwrap_or_default();
                    let mut editor = new_editor(seed.split('\n').map(str::to_string).collect());
                    // Start editing where the text ends, not at the top.
                    editor.move_cursor(CursorMove::Bottom);
                    editor.move_cursor(CursorMove::End);
                    self.editor = Some(editor);
                    self.editing = Some(t);
                    self.mode = Mode::EditTask;
                }
                Action::None
            }
            KeyCode::Char('/') => {
                self.mode = Mode::Search;
                Action::None
            }
            KeyCode::Char('?') => {
                self.mode = Mode::Help;
                Action::None
            }
            KeyCode::Enter => {
                if self.selected_task().is_some() {
                    self.mode = Mode::Detail;
                }
                Action::None
            }
            _ => Action::None,
        }
    }

    /// Move the cursor one column over, landing on the card at the remembered row
    /// intent. Deliberately leaves `last_row` alone so a hop through a short
    /// column and back returns to the row the operator asked for.
    fn step_col(&mut self, dir: isize) {
        let target = self.selected_col() as isize + dir;
        if target < 0 || target as usize >= self.columns().len() {
            return;
        }
        self.park_on(target as usize);
    }

    fn step_row(&mut self, dir: isize) {
        let cards = self.visible_cards(self.selected_col());
        if cards.is_empty() {
            return;
        }
        let row = (self.selected_row() as isize + dir).clamp(0, cards.len() as isize - 1) as usize;
        self.selected = Some(cards[row]);
        self.last_row = row;
    }

    fn move_card(&self, dir: isize) -> Action {
        let cols = self.column_ids();
        let target = self.selected_col() as isize + dir;
        if target < 0 || target as usize >= cols.len() {
            return Action::None;
        }
        match self.selected_task() {
            Some(task) => Action::Send(Intent::MoveCard {
                task,
                to_column: cols[target as usize].clone(),
                position: None,
            }),
            None => Action::None,
        }
    }

    /// Swap the selected card with its neighbour. `ReorderCard` carries an index
    /// into the whole column, but the cursor steps over *visible* cards, so the
    /// neighbour is mapped back to its board index — otherwise an active filter
    /// sends the card to an unrelated slot.
    fn reorder(&self, dir: isize) -> Action {
        let col = self.selected_col();
        let visible = self.visible_cards(col);
        let new = self.selected_row() as isize + dir;
        if new < 0 || new >= visible.len() as isize {
            return Action::None;
        }
        let Some(task) = self.selected_task() else { return Action::None };
        let neighbour = visible[new as usize];
        match self.column_cards(col).iter().position(|t| *t == neighbour) {
            Some(position) => Action::Send(Intent::ReorderCard { task, position }),
            None => Action::None,
        }
    }

    /// The commit chord for the multi-line modals: a bare Enter. Shift+Enter
    /// (and Ctrl+J, as a fallback) insert a newline instead — see `feed`. The
    /// run loop requests the kitty keyboard protocol so the terminal reports
    /// Shift+Enter distinctly from plain Enter; under tmux, which ignores that
    /// request, Shift+Enter arrives as a line feed, i.e. Ctrl+J.
    fn is_submit(key: &KeyEvent) -> bool {
        key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::SHIFT)
    }

    /// Route a key into an open modal editor, translating the newline chords —
    /// Shift+Enter and Ctrl+J — into an actual line break, since a bare Enter
    /// now submits.
    fn feed(editor: &mut TextArea<'static>, key: KeyEvent) {
        let shift_enter =
            key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT);
        let ctrl_j =
            key.code == KeyCode::Char('j') && key.modifiers.contains(KeyModifiers::CONTROL);
        if shift_enter || ctrl_j {
            editor.insert_newline();
        } else {
            editor.input(key);
        }
    }

    fn on_add(&mut self, key: KeyEvent) -> Action {
        if Self::is_submit(&key) {
            let text = self.editor_text().unwrap_or_default();
            let column = self.columns()[self.selected_col()].id.clone();
            self.close_editor();
            if text.trim().is_empty() {
                return Action::None;
            }
            return Action::Send(Intent::CreateTask { text, column });
        }
        match key.code {
            KeyCode::Esc => {
                self.close_editor();
                Action::None
            }
            _ => {
                if let Some(e) = self.editor.as_mut() {
                    Self::feed(e, key);
                }
                Action::None
            }
        }
    }

    fn on_edit(&mut self, key: KeyEvent) -> Action {
        if Self::is_submit(&key) {
            let text = self.editor_text().unwrap_or_default();
            let task = self.editing;
            self.close_editor();
            if text.trim().is_empty() {
                return Action::None;
            }
            return match task {
                Some(task) => Action::Send(Intent::EditTask { task, text }),
                None => Action::None,
            };
        }
        match key.code {
            KeyCode::Esc => {
                self.close_editor();
                Action::None
            }
            _ => {
                if let Some(e) = self.editor.as_mut() {
                    Self::feed(e, key);
                }
                Action::None
            }
        }
    }

    /// Tear down whichever modal editor is open and return to the board. Called
    /// by the run loop once the controller confirms a description write
    /// (`Response::Ok`); a no-op for the add/edit modals, which close themselves.
    pub fn close_editor(&mut self) {
        self.mode = Mode::Normal;
        self.editor = None;
        self.editing = None;
        self.desc_base = None;
    }

    fn on_search(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.filter.clear();
                self.sync();
                Action::None
            }
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                self.sync();
                Action::None
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.sync();
                Action::None
            }
            KeyCode::Char(c) => {
                self.filter.push(c);
                self.sync();
                Action::None
            }
            _ => Action::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::proto::Intent;
    use crate::model::TaskId;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use crate::tui::client::Snapshot;

    mod version_warning {
        use super::super::version_warning;
        use crate::model::proto::DaemonInfo;

        fn daemon(version: &str, problem: Option<&str>) -> DaemonInfo {
            DaemonInfo { version: version.into(), problem: problem.map(Into::into) }
        }

        #[test]
        fn nothing_to_say_when_versions_match_and_nothing_was_replaced() {
            assert_eq!(version_warning("0.2.0", false, Some(&daemon("0.2.0", None))), None);
        }

        #[test]
        fn a_daemon_that_does_not_report_itself_is_called_out() {
            let w = version_warning("0.2.0", false, None).unwrap();
            assert!(w.contains("does not report its version"), "{w}");
        }

        #[test]
        fn a_version_mismatch_names_both_sides() {
            let w = version_warning("0.2.0", false, Some(&daemon("0.1.1", None))).unwrap();
            assert!(w.contains("v0.1.1") && w.contains("v0.2.0"), "{w}");
        }

        #[test]
        fn the_daemons_problem_and_a_replaced_tui_are_both_reported() {
            let w = version_warning("0.2.0", true, Some(&daemon("0.2.0", Some("binary was removed")))).unwrap();
            assert!(w.contains("binary was removed"), "{w}");
            assert!(w.contains("this TUI's binary was replaced"), "{w}");
        }

        #[test]
        fn warnings_report_and_never_prescribe() {
            let all = [
                version_warning("0.2.0", true, None),
                version_warning("0.2.0", true, Some(&daemon("0.1.0", Some("binary was removed")))),
            ];
            for w in all.into_iter().flatten() {
                for fix in ["kanban stop", "kanban start", "restart it", "reinstall"] {
                    assert!(!w.contains(fix), "prescribes {fix:?}: {w}");
                }
            }
        }
    }

    fn key(c: char) -> KeyEvent { KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE) }

    // snapshot: inbox has task-0001, task-0002; other columns empty
    fn snap() -> Snapshot {
        use crate::controller::{store, apply::apply};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        apply(&root, Intent::CreateTask { text: "First".into(), column: "todo".parse().unwrap() }).unwrap();
        apply(&root, Intent::CreateTask { text: "Second".into(), column: "todo".parse().unwrap() }).unwrap();
        Snapshot { board: store::load_board(&root).unwrap(), tasks: store::load_all_tasks(&root).unwrap(), sessions: vec![], descriptions: Default::default(), daemon: None }
    }

    #[test]
    fn any_working_only_with_a_working_session() {
        use crate::model::proto::SessionView;
        use crate::model::AgentPhase;
        assert!(!App::new(snap()).any_working()); // no sessions
        let mut idle = snap();
        idle.sessions = vec![SessionView { task: TaskId::new(1), session_name: "s".into(), phase: AgentPhase::Idle, needs_human_input: true }];
        assert!(!App::new(idle).any_working()); // idle is not working
        let mut working = snap();
        working.sessions = vec![SessionView { task: TaskId::new(1), session_name: "s".into(), phase: AgentPhase::Working, needs_human_input: false }];
        assert!(App::new(working).any_working());
    }

    #[test]
    fn advance_spinner_increments_tick() {
        let mut app = App::new(snap());
        assert_eq!(app.spinner_tick(), 0);
        app.advance_spinner();
        app.advance_spinner();
        assert_eq!(app.spinner_tick(), 2);
    }

    #[test]
    fn session_for_finds_matching_session() {
        use crate::model::proto::SessionView;
        use crate::model::AgentPhase;
        let mut s = snap(); // existing helper: inbox has task-0001, task-0002
        s.sessions = vec![SessionView { task: TaskId::new(1), session_name: "kanban-task-0001".into(), phase: AgentPhase::WaitingHuman, needs_human_input: true }];
        let app = App::new(s);
        assert_eq!(app.session_for(TaskId::new(1)).unwrap().phase, AgentPhase::WaitingHuman);
        assert!(app.session_for(TaskId::new(2)).is_none());
    }

    /// A snapshot of four cards in `todo`, with a session per `(task, phase)` pair.
    fn snap_with_sessions(phases: &[(u32, crate::model::AgentPhase)]) -> Snapshot {
        use crate::controller::{apply::apply, store};
        use crate::model::proto::SessionView;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        for title in ["One", "Two", "Three", "Four"] {
            apply(&root, Intent::CreateTask { text: title.into(), column: "todo".parse().unwrap() }).unwrap();
        }
        Snapshot {
            board: store::load_board(&root).unwrap(),
            tasks: store::load_all_tasks(&root).unwrap(),
            sessions: phases
                .iter()
                .map(|(n, phase)| SessionView {
                    task: TaskId::new(*n),
                    session_name: format!("kanban-task-{n:04}"),
                    phase: *phase,
                    needs_human_input: phase.needs_human_input(),
                })
                .collect(),
            descriptions: Default::default(),
            daemon: None,
        }
    }

    #[test]
    fn blocked_after_skips_working_sessions_and_cards_without_one() {
        use crate::model::AgentPhase;
        let app = App::new(snap_with_sessions(&[
            (1, AgentPhase::WaitingHuman),
            (2, AgentPhase::Working),
            (4, AgentPhase::Idle),
        ]));
        // task-0003 has no session at all, task-0002 is busy: 1 → 4.
        assert_eq!(app.blocked_after(TaskId::new(1), 1), Some(TaskId::new(4)));
    }

    #[test]
    fn blocked_after_wraps_in_both_directions() {
        use crate::model::AgentPhase;
        let app = App::new(snap_with_sessions(&[(1, AgentPhase::Idle), (3, AgentPhase::WaitingHuman)]));
        assert_eq!(app.blocked_after(TaskId::new(3), 1), Some(TaskId::new(1)));
        assert_eq!(app.blocked_after(TaskId::new(1), -1), Some(TaskId::new(3)));
    }

    #[test]
    fn blocked_after_crosses_columns_in_board_order() {
        use crate::model::AgentPhase;
        use crate::model::proto::SessionView;
        let ws = Workspace::with_cards(&["One", "Two", "Three"]);
        let to_column = ws.snapshot().board.columns()[1].id.clone();
        ws.apply(Intent::MoveCard { task: TaskId::new(3), to_column, position: Some(0) });
        let mut s = ws.snapshot();
        s.sessions = vec![SessionView {
            task: TaskId::new(3),
            session_name: "kanban-task-0003".into(),
            phase: AgentPhase::WaitingHuman,
            needs_human_input: true,
        }];
        let app = App::new(s);
        assert_eq!(app.blocked_after(TaskId::new(1), 1), Some(TaskId::new(3)));
    }

    #[test]
    fn blocked_after_ignores_an_interrupted_agent() {
        use crate::model::AgentPhase;
        let app = App::new(snap_with_sessions(&[
            (1, AgentPhase::WaitingHuman),
            (2, AgentPhase::Interrupted),
        ]));
        assert_eq!(app.blocked_after(TaskId::new(1), 1), None);
    }

    #[test]
    fn blocked_after_finds_nothing_when_only_the_current_card_is_blocked() {
        use crate::model::AgentPhase;
        let app = App::new(snap_with_sessions(&[(2, AgentPhase::WaitingHuman)]));
        assert_eq!(app.blocked_after(TaskId::new(2), 1), None);
        assert_eq!(app.blocked_after(TaskId::new(2), -1), None);
    }

    #[test]
    fn blocked_after_only_cycles_cards_the_filter_leaves_visible() {
        use crate::model::AgentPhase;
        let mut app = App::new(snap_with_sessions(&[
            (1, AgentPhase::WaitingHuman),
            (2, AgentPhase::WaitingHuman),
            (4, AgentPhase::WaitingHuman),
        ]));
        app.on_key(key('/'));
        for c in "our".chars() {
            app.on_key(key(c));
        }
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        // Only "Four" survives the filter, so there is nowhere else to go.
        assert_eq!(app.blocked_after(TaskId::new(4), 1), None);
    }

    #[test]
    fn j_k_move_card_selection() {
        let mut app = App::new(snap());
        assert_eq!(app.selected_row(), 0);
        app.on_key(key('j'));
        assert_eq!(app.selected_row(), 1);
        app.on_key(key('k'));
        assert_eq!(app.selected_row(), 0);
    }

    #[test]
    fn l_h_change_columns_and_clamp_row() {
        let mut app = App::new(snap());
        app.on_key(key('j')); // row 1 in inbox
        let before = app.selected_col();
        app.on_key(key('l')); // move to ready (empty)
        assert!(app.selected_col() > before);
        assert_eq!(app.selected_row(), 0); // clamps in empty column
    }

    /// A live workspace: intents can be applied and a fresh snapshot taken, so a
    /// test can play out the round trip the cursor depends on — keypress, board
    /// write, new snapshot.
    struct Workspace {
        _dir: tempfile::TempDir,
        root: std::path::PathBuf,
    }

    impl Workspace {
        fn with_cards(titles: &[&str]) -> Workspace {
            use crate::controller::{apply::apply, store};
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join(".kanban");
            store::init_workspace(&root).unwrap();
            for t in titles {
                apply(&root, Intent::CreateTask { text: (*t).into(), column: "todo".parse().unwrap() }).unwrap();
            }
            Workspace { _dir: dir, root }
        }

        fn apply(&self, intent: Intent) {
            crate::controller::apply::apply(&self.root, intent).unwrap();
        }

        fn snapshot(&self) -> Snapshot {
            use crate::controller::store;
            Snapshot {
                board: store::load_board(&self.root).unwrap(),
                tasks: store::load_all_tasks(&self.root).unwrap(),
                sessions: vec![],
                descriptions: Default::default(),
                daemon: None,
            }
        }

        /// Send whatever intent the key produced back through the controller and
        /// hand the app the resulting snapshot, as the run loop would.
        fn round_trip(&self, app: &mut App, k: KeyEvent) {
            if let Action::Send(intent) = app.on_key(k) {
                self.apply(intent);
            }
            app.set_snapshot(self.snapshot());
        }
    }

    fn shift(c: char) -> KeyEvent { KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT) }

    #[test]
    fn selection_follows_a_card_moved_across_columns() {
        let ws = Workspace::with_cards(&["First", "Second"]);
        let mut app = App::new(ws.snapshot());
        ws.round_trip(&mut app, shift('L'));
        assert_eq!(app.selected_task(), Some(TaskId::new(1)));
        assert_eq!(app.selected_col(), 1); // todo -> doing
    }

    #[test]
    fn selection_follows_a_card_reordered_within_its_column() {
        let ws = Workspace::with_cards(&["First", "Second"]);
        let mut app = App::new(ws.snapshot());
        ws.round_trip(&mut app, shift('J'));
        assert_eq!(app.selected_task(), Some(TaskId::new(1)));
        assert_eq!(app.selected_row(), 1);
    }

    #[test]
    fn selection_follows_a_card_moved_by_someone_else() {
        let ws = Workspace::with_cards(&["First", "Second"]);
        let mut app = App::new(ws.snapshot());
        ws.apply(Intent::MoveCard {
            task: TaskId::new(1),
            to_column: "done".parse().unwrap(),
            position: None,
        });
        app.set_snapshot(ws.snapshot());
        assert_eq!(app.selected_task(), Some(TaskId::new(1)));
        assert_eq!(app.selected_col(), 2);
    }

    #[test]
    fn cursor_falls_back_to_the_remembered_row_when_the_selected_card_goes_away() {
        let ws = Workspace::with_cards(&["First", "Second", "Third"]);
        let mut app = App::new(ws.snapshot());
        app.on_key(key('j'));
        app.on_key(key('j')); // row 2: task-0003
        ws.apply(Intent::ArchiveTask { task: TaskId::new(3) });
        app.set_snapshot(ws.snapshot());
        assert_eq!(app.selected_row(), 1); // clamped onto the last card
        assert_eq!(app.selected_task(), Some(TaskId::new(2)));
    }

    #[test]
    fn parking_on_an_empty_column_selects_a_card_that_later_appears() {
        let ws = Workspace::with_cards(&["First"]);
        let mut app = App::new(ws.snapshot());
        app.on_key(key('l')); // doing is empty
        assert_eq!(app.selected_task(), None);
        assert_eq!(app.selected_col(), 1);
        ws.apply(Intent::MoveCard {
            task: TaskId::new(1),
            to_column: "doing".parse().unwrap(),
            position: None,
        });
        app.set_snapshot(ws.snapshot());
        assert_eq!(app.selected_task(), Some(TaskId::new(1)));
    }

    #[test]
    fn a_hop_through_a_short_column_keeps_the_row_intent() {
        let ws = Workspace::with_cards(&["First", "Second"]);
        let mut app = App::new(ws.snapshot());
        app.on_key(key('j')); // row 1 in todo
        app.on_key(key('l')); // doing is empty, so the row has nowhere to go
        app.on_key(key('h'));
        assert_eq!(app.selected_row(), 1);
        assert_eq!(app.selected_task(), Some(TaskId::new(2)));
    }

    #[test]
    fn reorder_sends_a_board_position_not_a_visible_one() {
        let ws = Workspace::with_cards(&["keep alpha", "hidden", "keep beta"]);
        let mut app = App::new(ws.snapshot());
        for c in "/keep".chars() {
            app.on_key(key(c));
        }
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        // both 'keep' cards are visible; the cursor is on the first at board index
        // 0 and its visible neighbour lives at board index 2.
        assert_eq!(
            app.on_key(shift('J')),
            Action::Send(Intent::ReorderCard { task: TaskId::new(1), position: 2 })
        );
    }

    #[test]
    fn q_quits() {
        let mut app = App::new(snap());
        assert_eq!(app.on_key(key('q')), Action::Quit);
    }

    #[test]
    fn shift_l_emits_move_card_intent() {
        let mut app = App::new(snap()); // selected task-0001 in todo (col 0)
        let action = app.on_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT));
        match action {
            Action::Send(Intent::MoveCard { task, to_column, .. }) => {
                assert_eq!(task, TaskId::new(1));
                assert_eq!(to_column.as_str(), "doing"); // todo -> doing (next column)
            }
            o => panic!("expected MoveCard, got {o:?}"),
        }
    }

    #[test]
    fn d_emits_archive_intent() {
        let mut app = App::new(snap());
        assert_eq!(app.on_key(key('d')), Action::Send(Intent::ArchiveTask { task: TaskId::new(1) }));
    }

    fn snap_with_phase(phase: crate::model::AgentPhase) -> Snapshot {
        let mut s = snap();
        s.sessions = vec![crate::model::proto::SessionView {
            task: TaskId::new(1),
            session_name: "kanban-task-0001".into(),
            phase,
            needs_human_input: phase.needs_human_input(),
        }];
        s
    }

    #[test]
    fn t_resumes_an_interrupted_session_instead_of_attaching_to_a_dead_one() {
        // Opening a session the machine killed brings it back: attaching to its
        // vanished tmux session would just fail.
        let mut app = App::new(snap_with_phase(crate::model::AgentPhase::Interrupted));
        assert_eq!(app.on_key(key('t')), Action::ResumeAndOpen { task: TaskId::new(1), fullscreen: false });
    }

    #[test]
    fn shift_t_resumes_an_interrupted_session_too() {
        let mut app = App::new(snap_with_phase(crate::model::AgentPhase::Interrupted));
        assert_eq!(app.on_key(key('T')), Action::ResumeAndOpen { task: TaskId::new(1), fullscreen: true });
    }

    #[test]
    fn t_does_not_resume_a_session_that_is_still_running() {
        // Resume is recovery, not restart: resuming a live agent would run two
        // agents against one task.
        let mut app = App::new(snap_with_phase(crate::model::AgentPhase::Working));
        assert_eq!(app.on_key(key('t')), Action::OpenTerminal("kanban-task-0001".into()));
    }

    #[test]
    fn c_emits_handoff_intent() {
        let mut app = App::new(snap());
        let action = app.on_key(key('c'));
        assert_eq!(action, Action::Send(Intent::Handoff { task: TaskId::new(1), worker: "claude".into() }));
    }

    #[test]
    fn c_says_what_it_will_do_to_a_card_that_already_has_a_session() {
        // The controller converges instead of refusing, so the status line is the
        // only thing telling a mis-keyed `c` apart from a real handoff.
        let mut app = App::new(snap());
        app.on_key(key('c'));
        assert_eq!(app.status.as_deref(), Some("handing off task-0001"));

        let mut app = App::new(snap_with_phase(crate::model::AgentPhase::Interrupted));
        app.on_key(key('c'));
        assert_eq!(app.status.as_deref(), Some("resuming task-0001"));

        let mut app = App::new(snap_with_phase(crate::model::AgentPhase::Working));
        app.on_key(key('c'));
        assert_eq!(app.status.as_deref(), Some("task-0001 is already running"));
    }

    #[test]
    fn add_task_flow_emits_create_intent_with_combined_text() {
        let mut app = App::new(snap());
        app.on_key(key('a'));
        assert!(matches!(app.mode(), Mode::AddTask));
        // type a title line, a blank line, then a summary line
        app.on_key(key('H')); app.on_key(key('i'));
        app.on_key(ctrl('j')); // Ctrl+J inserts a newline in the box, not submit
        app.on_key(ctrl('j'));
        app.on_key(key('m')); app.on_key(key('e'));
        let action = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // Enter submits
        match action {
            Action::Send(Intent::CreateTask { text, column }) => {
                assert_eq!(text, "Hi\n\nme");
                assert_eq!(column.as_str(), "todo");
            }
            o => panic!("expected CreateTask, got {o:?}"),
        }
        assert!(matches!(app.mode(), Mode::Normal));
    }

    #[test]
    fn shift_enter_inserts_newline_without_submitting() {
        let mut app = App::new(snap());
        app.on_key(key('a'));
        app.on_key(key('H')); app.on_key(key('i'));
        // Shift+Enter is a newline, not a submit — the box stays open.
        let action = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(action, Action::None);
        assert!(matches!(app.mode(), Mode::AddTask), "still editing after Shift+Enter");
        app.on_key(key('y'));
        assert_eq!(app.editor_text().as_deref(), Some("Hi\ny"));
        // A bare Enter then submits the whole box.
        let action = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::Send(Intent::CreateTask { .. })));
    }

    #[test]
    fn paste_keeps_its_newlines_and_leaves_the_box_open() {
        let mut app = App::new(snap());
        app.on_key(key('a'));
        app.on_paste("one\ntwo");
        assert_eq!(app.editor_text().as_deref(), Some("one\ntwo"));
        assert!(matches!(app.mode(), Mode::AddTask), "a paste is not a submit");
    }

    #[test]
    fn paste_into_search_flattens_newlines() {
        let mut app = App::new(snap());
        app.on_key(key('/'));
        app.on_paste("fir\nst");
        assert!(matches!(app.mode(), Mode::Search));
        assert_eq!(app.filter, "fir st");
    }

    #[test]
    fn add_task_empty_box_is_cancelled() {
        let mut app = App::new(snap());
        app.on_key(key('a'));
        assert_eq!(app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), Action::None, "empty box sends nothing");
        assert!(matches!(app.mode(), Mode::Normal));
    }

    #[test]
    fn t_opens_terminal_when_session_present() {
        use crate::model::proto::SessionView;
        use crate::model::AgentPhase;
        let mut s = snap();
        s.sessions = vec![SessionView { task: TaskId::new(1), session_name: "kanban-task-0001".into(), phase: AgentPhase::Working, needs_human_input: false }];
        let mut app = App::new(s);
        assert_eq!(app.on_key(key('t')), Action::OpenTerminal("kanban-task-0001".into()));
    }

    #[test]
    fn t_without_session_is_noop() {
        let mut app = App::new(snap()); // no sessions
        assert_eq!(app.on_key(key('t')), Action::None);
    }

    #[test]
    fn shift_t_attaches_fullscreen_when_session_present() {
        use crate::model::proto::SessionView;
        use crate::model::AgentPhase;
        let mut s = snap();
        s.sessions = vec![SessionView { task: TaskId::new(1), session_name: "kanban-task-0001".into(), phase: AgentPhase::Working, needs_human_input: false }];
        let mut app = App::new(s);
        assert_eq!(app.on_key(key('T')), Action::AttachFullscreen("kanban-task-0001".into()));
    }

    #[test]
    fn shift_t_without_session_is_noop() {
        let mut app = App::new(snap()); // no sessions
        assert_eq!(app.on_key(key('T')), Action::None);
    }

    #[test]
    fn enter_and_exit_terminal_toggle_mode() {
        let mut app = App::new(snap());
        app.enter_terminal();
        assert!(matches!(app.mode(), Mode::Terminal));
        app.exit_terminal();
        assert!(matches!(app.mode(), Mode::Normal));
    }

    #[test]
    fn esc_cancels_add() {
        let mut app = App::new(snap());
        app.on_key(key('a'));
        app.on_key(key('x'));
        let action = app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(action, Action::None);
        assert!(matches!(app.mode(), Mode::Normal));
    }

    #[test]
    fn e_opens_edit_task_seeded_with_current_and_submits() {
        let mut app = App::new(snap()); // task-0001 title "First", no summary
        app.on_key(key('e'));
        assert!(matches!(app.mode(), Mode::EditTask));
        assert_eq!(app.editor_text().as_deref(), Some("First"), "seeded with current title");
        // Enter submits the box verbatim as the combined text.
        let action = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, Action::Send(Intent::EditTask { task: TaskId::new(1), text: "First".into() }));
        assert!(matches!(app.mode(), Mode::Normal));
    }

    #[test]
    fn e_seeds_edit_box_with_title_blank_line_and_summary() {
        use crate::controller::{store, apply::apply};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        apply(&root, Intent::CreateTask { text: "Title\n\nSome summary".into(), column: "todo".parse().unwrap() }).unwrap();
        let s = Snapshot { board: store::load_board(&root).unwrap(), tasks: store::load_all_tasks(&root).unwrap(), sessions: vec![], descriptions: Default::default(), daemon: None };
        let mut app = App::new(s);
        app.on_key(key('e'));
        assert_eq!(app.editor_text().as_deref(), Some("Title\n\nSome summary"));
    }

    fn ctrl(c: char) -> KeyEvent { KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL) }

    // snapshot where task-0001 has a known long-form description on record.
    fn snap_with_desc(desc: &str) -> Snapshot {
        let mut s = snap();
        s.descriptions.insert(TaskId::new(1), desc.to_string());
        s
    }

    #[test]
    fn e_in_detail_opens_description_editor_seeded_with_current() {
        let mut app = App::new(snap_with_desc("# A\nline two\n"));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // -> Detail (task-0001)
        assert!(matches!(app.mode(), Mode::Detail));
        app.on_key(key('e')); // -> edit description
        assert!(matches!(app.mode(), Mode::EditDescription));
        assert_eq!(app.editor_text().as_deref(), Some("# A\nline two\n"));
    }

    #[test]
    fn enter_emits_edit_description_and_keeps_editor_open() {
        let mut app = App::new(snap_with_desc("# A\n"));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // -> Detail
        app.on_key(key('e'));
        app.on_key(key('X')); // type into the buffer
        let action = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        match action {
            Action::Send(Intent::EditDescription { task, base, description }) => {
                assert_eq!(task, TaskId::new(1));
                assert_eq!(base, Some("# A\n".into()), "base must be exactly what was seeded");
                assert!(description.contains('X'), "edited buffer should be sent");
            }
            o => panic!("expected EditDescription, got {o:?}"),
        }
        // editor stays open until the server confirms — so a conflict can restore it
        assert!(matches!(app.mode(), Mode::EditDescription));
    }

    #[test]
    fn esc_cancels_description_editor() {
        let mut app = App::new(snap_with_desc("# A\n"));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.on_key(key('e'));
        let action = app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(action, Action::None);
        assert!(matches!(app.mode(), Mode::Normal));
        assert!(app.editor_text().is_none());
    }

    #[test]
    fn close_editor_returns_to_board() {
        let mut app = App::new(snap_with_desc("# A\n"));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.on_key(key('e'));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // save keeps it open
        app.close_editor(); // run loop calls this on Response::Ok
        assert!(matches!(app.mode(), Mode::Normal));
        assert!(app.editor_text().is_none());
    }

    #[test]
    fn description_conflict_rebases_keeps_buffer_and_warns() {
        let mut app = App::new(snap_with_desc("# A\n"));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.on_key(key('e'));
        app.on_key(key('X'));
        let saved = match app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            Action::Send(Intent::EditDescription { description, .. }) => description,
            o => panic!("expected EditDescription, got {o:?}"),
        };
        // server says someone else wrote it meanwhile
        app.on_description_conflict(Some("# A\nother worker\n".into()));
        // still editing, buffer preserved, base rebased so a re-save wins, warning shown
        assert!(matches!(app.mode(), Mode::EditDescription));
        assert_eq!(app.editor_text().as_deref(), Some(saved.as_str()));
        assert!(app.status.as_deref().unwrap_or("").to_lowercase().contains("disk"));
        let action = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        match action {
            Action::Send(Intent::EditDescription { base, .. }) =>
                assert_eq!(base, Some("# A\nother worker\n".into()), "re-save must be based on the new on-disk content"),
            o => panic!("expected EditDescription, got {o:?}"),
        }
    }

    #[test]
    fn slash_filters_cards_by_title() {
        let mut app = App::new(snap()); // inbox: "First"(1), "Second"(2)
        app.on_key(key('/'));
        assert!(matches!(app.mode(), Mode::Search));
        app.on_key(key('S')); app.on_key(key('e'));
        assert_eq!(app.visible_cards(0), vec![TaskId::new(2)]); // col 0 = inbox; only "Second" matches "Se"
    }

    #[test]
    fn empty_filter_shows_all_cards() {
        let app = App::new(snap());
        assert_eq!(app.visible_cards(0), app.column_cards(0)); // no filter == all
    }

    #[test]
    fn select_task_moves_the_cursor_onto_the_card() {
        let mut app = App::new(snap()); // todo: task-0001, task-0002
        app.select_task(TaskId::new(2));
        assert_eq!(app.selected_task(), Some(TaskId::new(2)));
    }

    #[test]
    fn select_task_finds_a_card_in_another_column() {
        use crate::controller::{store, apply::apply};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        apply(&root, Intent::CreateTask { text: "First".into(), column: "todo".parse().unwrap() }).unwrap();
        apply(&root, Intent::CreateTask { text: "Second".into(), column: "doing".parse().unwrap() }).unwrap();
        let s = Snapshot { board: store::load_board(&root).unwrap(), tasks: store::load_all_tasks(&root).unwrap(), sessions: vec![], descriptions: Default::default(), daemon: None };
        let mut app = App::new(s);
        app.select_task(TaskId::new(2));
        assert_eq!(app.selected_col(), 1);
        assert_eq!(app.selected_task(), Some(TaskId::new(2)));
    }

    #[test]
    fn select_task_leaves_the_cursor_alone_when_the_filter_hides_the_card() {
        let mut app = App::new(snap());
        app.on_key(key('/'));
        app.on_key(key('F')); // only "First" (task-0001) is visible
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.select_task(TaskId::new(2));
        assert_eq!(app.selected_task(), Some(TaskId::new(1)));
    }

    #[test]
    fn enter_opens_detail_then_closes() {
        let mut app = App::new(snap());
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode(), Mode::Detail));
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode(), Mode::Normal));
    }
}
