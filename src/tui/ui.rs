// rendering — Task 4

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui::Frame;

use crate::model::{AgentPhase, TaskId};
use crate::tui::app::{App, Mode};

/// `Working` spinner frames (Claude itself is working) — one entry per render
/// tick. A dot that breathes: small, swelling, full, shrinking, lingering at the
/// two ends. Same 16-frame loop as `COMET`, so both cycle at the same rate.
const BREATHING: [char; 16] = [
    '·', '·', '·', '·', '·', '·', '•', '•',
    '●', '●', '●', '●', '●', '●', '•', '•',
];

/// `Background` spinner frames (Claude's turn is over, a background shell task
/// still runs) — one entry per render tick. A braille "comet": one
/// dot at the start, a tail that grows behind the rotating head to four dots,
/// then unwinds back to one. Baked from a 1-revolution / tail-4 envelope with
/// eased timing (slow at the ends, fast through the middle, via repeated frames),
/// so rendering is a plain table index — no per-frame math.
const COMET: [char; 16] = [
    '⠁', '⠁', '⠁', '⠉', '⠉', '⠙', '⠙', '⠹',
    '⢹', '⣰', '⣰', '⣄', '⣄', '⠆', '⠆', '⠆',
];

/// Shown when a worker needs a human: idle, waiting on a permission prompt, or failed.
const WARNING: char = '\u{f071}'; // nf-fa-warning

fn breathing_frame(tick: u64) -> char {
    BREATHING[(tick % BREATHING.len() as u64) as usize]
}

fn comet_frame(tick: u64) -> char {
    COMET[(tick % COMET.len() as u64) as usize]
}

/// Render the full board: one bordered column per board column, a footer key
/// hint, and (when active) a centered overlay. When the terminal popup is open,
/// `term_screen` carries the live PTY screen to render.
pub fn render(f: &mut Frame, app: &App, term_screen: Option<&tui_term::vt100::Screen>) {
    let warning_rows = if app.warning().is_some() { 1 } else { 0 };
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(warning_rows), Constraint::Length(1)])
        .split(f.area());
    let board_area = outer[0];
    let footer_area = outer[2];
    if let Some(warning) = app.warning() {
        f.render_widget(
            Paragraph::new(format!("⚠ {warning}")).style(Style::default().fg(Color::Yellow)),
            outer[1],
        );
    }

    let columns = app.columns();
    let n = columns.len();
    if n > 0 {
        let constraints: Vec<Constraint> =
            (0..n).map(|_| Constraint::Ratio(1, n as u32)).collect();
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(constraints)
            .split(board_area);

        for (i, column) in columns.iter().enumerate() {
            let selected_col = app.selected_col() == i;
            let border_style = if selected_col {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(column.title.clone());

            let items: Vec<ListItem> = app
                .visible_cards(i)
                .iter()
                .enumerate()
                .map(|(row, task)| {
                    let mut title = card_title(app, *task);
                    if has_jira(app, *task) {
                        title = format!("{title} [J]");
                    }
                    let selected = selected_col && app.selected_row() == row;
                    // Leading status icon: a breathing dot while Claude works, a
                    // braille comet while only a background shell task runs, a
                    // warning when it needs a human, nothing otherwise. A fixed two-cell prefix
                    // keeps titles aligned across all cards. The warning is red,
                    // but on the highlighted card REVERSED would turn that red
                    // into a red background, so drop the colour when selected.
                    let icon = match app.session_for(*task).map(|s| s.phase) {
                        Some(AgentPhase::Working) => {
                            Span::raw(format!("{} ", breathing_frame(app.spinner_tick())))
                        }
                        Some(AgentPhase::Background) => {
                            Span::raw(format!("{} ", comet_frame(app.spinner_tick())))
                        }
                        Some(AgentPhase::Idle | AgentPhase::WaitingHuman | AgentPhase::Failed | AgentPhase::Interrupted) => {
                            let icon_style = if selected {
                                Style::default()
                            } else {
                                Style::default().fg(Color::Red)
                            };
                            Span::styled(format!("{WARNING} "), icon_style)
                        }
                        _ => Span::raw("  "),
                    };
                    let mut style = Style::default();
                    if selected {
                        style = style.add_modifier(Modifier::REVERSED);
                    }
                    ListItem::new(Line::from(vec![icon, Span::raw(title)])).style(style)
                })
                .collect();

            let list = List::new(items).block(block);
            f.render_widget(list, chunks[i]);
        }
    }

    let footer = if matches!(app.mode(), Mode::Search) || !app.filter().is_empty() {
        Paragraph::new(format!("/{}", app.filter())).style(Style::default().fg(Color::Yellow))
    } else if let (Mode::Normal, Some(status)) = (app.mode(), &app.status) {
        // Replies to the last action (a refused handoff, a lost daemon) would
        // otherwise only ever be drawn inside an editor overlay.
        Paragraph::new(status.as_str())
    } else {
        Paragraph::new(
            "h/l/j/k move · H/L move card · J/K reorder · a add · e edit · / search · c hand off · t terminal · D done · d archive · ? help · q quit",
        )
        .style(Style::default().fg(Color::DarkGray))
    };
    f.render_widget(footer, footer_area);

    match app.mode() {
        Mode::AddTask => {
            // Combined title/summary box: first line is the title, the body after
            // a blank line is the summary (git commit-message style).
            let height = (f.area().height.saturating_mul(40) / 100).max(6);
            render_editor_overlay(f, app, "New task — title, blank line, then summary".to_string(), 60, height);
        }
        Mode::EditTask => {
            let title = app
                .detail_task()
                .map(|t| format!("Edit task — {}", t.spec.title))
                .unwrap_or_else(|| "Edit task".to_string());
            let height = (f.area().height.saturating_mul(40) / 100).max(6);
            render_editor_overlay(f, app, title, 60, height);
        }
        Mode::Help => {
            let lines = [
                "Keys:",
                "  h / l        move selection between columns",
                "  j / k        move selection between cards",
                "  H / L        move card to prev / next column",
                "  J / K        reorder card down / up",
                "  a            add task",
                "  Enter        open task detail (e edits description)",
                "  c            hand off selected task (resumes it if it",
                "               already has a session)",
                "  t / T        open the task's terminal (popup / fullscreen);",
                "               a shell if it has no agent; never resumes it",
                "  in the popup: Ctrl+G q closes, r re-hands off (resumes),",
                "               d marks done, n / p jump to the next /",
                "               previous blocked card",
                "  D            mark done: card to done, terminal closed",
                "  d            archive selected task",
                "  ?            toggle this help",
                "  q            quit",
                "",
                "Press any key to close.",
            ];
            let height = lines.len() as u16 + 2;
            let area = centered_rect(50, height, f.area());
            let block = Block::default()
                .borders(Borders::ALL)
                .title("Help")
                .border_style(Style::default().fg(Color::Yellow));
            let para = Paragraph::new(lines.join("\n")).block(block);
            f.render_widget(Clear, area);
            f.render_widget(para, area);
        }
        Mode::Detail => {
            if let Some(task) = app.detail_task() {
                let spec = &task.spec;
                let mut lines: Vec<String> = Vec::new();
                lines.push(spec.title.clone());
                lines.push(String::new());
                if !spec.summary.is_empty() {
                    lines.push(spec.summary.clone());
                    lines.push(String::new());
                }
                // Long-form description from the task's description.md. Rendered
                // verbatim (Markdown source), one board line per source line.
                if let Some(desc) = app.detail_description().map(str::trim).filter(|d| !d.is_empty()) {
                    lines.push("Description:".to_string());
                    for line in desc.lines() {
                        lines.push(format!("  {line}"));
                    }
                    lines.push(String::new());
                }
                if !spec.acceptance_criteria.is_empty() {
                    lines.push("Acceptance criteria:".to_string());
                    for ac in &spec.acceptance_criteria {
                        lines.push(format!("  - {ac}"));
                    }
                    lines.push(String::new());
                }
                if let Some(repo) = &spec.repo {
                    lines.push(format!("Repo: {repo}"));
                }
                if let Some(key) = &spec.jira.key {
                    lines.push(format!("Jira: {key}"));
                }
                if let Some(url) = &spec.jira.url {
                    lines.push(format!("Jira URL: {url}"));
                }
                lines.push(String::new());
                lines.push("Press e to edit description · Esc / Enter / q to close.".to_string());

                let height = lines.len() as u16 + 2;
                let area = centered_rect(60, height, f.area());
                let block = Block::default()
                    .borders(Borders::ALL)
                    .title("Task detail")
                    .border_style(Style::default().fg(Color::Yellow));
                let para = Paragraph::new(lines.join("\n")).block(block).wrap(Wrap { trim: false });
                f.render_widget(Clear, area);
                f.render_widget(para, area);
            }
        }
        Mode::EditDescription => {
            let title = app
                .detail_task()
                .map(|t| format!("Edit description — {}", t.spec.title))
                .unwrap_or_else(|| "Edit description".to_string());
            // A tall overlay: descriptions are long-form prose.
            let height = (f.area().height.saturating_mul(60) / 100).max(3);
            render_editor_overlay(f, app, title, 70, height);
        }
        Mode::Terminal => {
            if let Some(screen) = term_screen {
                let title = app
                    .selected_task()
                    .map(|task| terminal_popup_title(app, task))
                    .unwrap_or_else(|| "terminal".to_string());
                crate::tui::term::render_terminal_popup(f, f.area(), screen, &title);
            }
        }
        Mode::Normal | Mode::Search => {}
    }
}

/// Whether a task has a Jira key set in the snapshot.
fn has_jira(app: &App, task: TaskId) -> bool {
    let name = task.to_string();
    app.snapshot()
        .tasks
        .iter()
        .find(|t| t.metadata.name == name)
        .map(|t| t.spec.jira.key.is_some())
        .unwrap_or(false)
}

/// Look up a card's display title from the snapshot, falling back to the id.
fn card_title(app: &App, task: TaskId) -> String {
    task_title(app, task).unwrap_or_else(|| task.to_string())
}

fn task_title(app: &App, task: TaskId) -> Option<String> {
    let name = task.to_string();
    app.snapshot()
        .tasks
        .iter()
        .find(|t| t.metadata.name == name)
        .map(|t| t.spec.title.clone())
}

/// The popup border identifies the agent for a human, so it leads with the task's
/// title; the tmux session name is only a fallback for a task the snapshot lost.
fn terminal_popup_title(app: &App, task: TaskId) -> String {
    match task_title(app, task) {
        Some(title) => format!("{task}: {title}"),
        None => crate::model::terminal::SessionName::for_task(task).to_string(),
    }
}

/// A `Rect` of the given width (as a percentage) and absolute height, centered
/// inside `area`.
fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let width = area.width.saturating_mul(percent_x) / 100;
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let height = height.min(area.height);
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect { x, y, width, height }
}

/// Render a centered modal text-editor overlay (add task, edit task, edit
/// description) with a yellow border, a save/cancel hint, and any status message
/// surfaced in red along the bottom border. No-op if no editor is open.
fn render_editor_overlay(f: &mut Frame, app: &App, title: String, percent_x: u16, height: u16) {
    let Some(editor) = app.editor() else { return };
    let area = centered_rect(percent_x, height, f.area());
    let mut block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .title_bottom("Enter save · Shift+Enter newline · Esc cancel")
        .border_style(Style::default().fg(Color::Yellow));
    if let Some(status) = &app.status {
        block = block.title_bottom(Span::styled(
            format!(" {status} "),
            Style::default().fg(Color::Red),
        ));
    }
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    f.render_widget(editor, inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::App;
    use ratatui::{backend::TestBackend, Terminal};

    fn snap() -> crate::tui::client::Snapshot {
        use crate::controller::{store, apply::apply};
        use crate::model::proto::Intent;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        apply(&root, Intent::CreateTask { text: "Buy milk".into(), column: "todo".parse().unwrap() }).unwrap();
        crate::tui::client::Snapshot { board: store::load_board(&root).unwrap(), tasks: store::load_all_tasks(&root).unwrap(), sessions: vec![], descriptions: Default::default(), daemon: None }
    }

    fn snap_detail() -> crate::tui::client::Snapshot {
        use crate::controller::{store, apply::apply};
        use crate::model::proto::Intent;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        apply(&root, Intent::CreateTask { text: "Buy milk".into(), column: "todo".parse().unwrap() }).unwrap();
        let mut task = store::load_task(&root, TaskId::new(1)).unwrap();
        task.spec.summary = "from the shop".into();
        store::save_task(&root, &task).unwrap();
        // A description is authored during handoff, not at create time; simulate
        // a task that already has one so the detail overlay has prose to render.
        let mut descriptions = std::collections::BTreeMap::new();
        descriptions.insert(TaskId::new(1), "# Buy milk\n".to_string());
        crate::tui::client::Snapshot { board: store::load_board(&root).unwrap(), tasks: store::load_all_tasks(&root).unwrap(), sessions: vec![], descriptions, daemon: None }
    }

    #[test]
    fn detail_overlay_shows_title_and_summary() {
        let mut app = App::new(snap_detail());
        app.on_key(crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE));
        let backend = TestBackend::new(160, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &app, None)).unwrap();
        let text: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Buy milk"));
        assert!(text.contains("from the shop"));
    }

    fn screen(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(160, 30)).unwrap();
        terminal.draw(|f| render(f, app, None)).unwrap();
        terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn a_daemon_that_does_not_report_its_version_gets_a_warning_line() {
        // `snap()` carries no daemon info, as from a daemon predating it.
        let text = screen(&App::new(snap()));
        assert!(text.contains("⚠ daemon does not report its version"), "{text}");
        assert!(text.contains("q quit"), "the key hints stay");
    }

    #[test]
    fn a_status_message_shows_on_the_board_until_the_next_key() {
        let mut s = snap();
        s.daemon = Some(crate::model::proto::DaemonInfo::current());
        let mut app = App::new(s);
        app.status = Some("kanban binary at /usr/bin/kanban was replaced".into());
        let text = screen(&app);
        assert!(text.contains("was replaced"), "{text}");
        assert!(!text.contains("q quit"), "the message takes the hint line");
        app.on_key(crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Char('j'), crossterm::event::KeyModifiers::NONE));
        assert!(screen(&app).contains("q quit"), "hints come back after a key");
    }

    #[test]
    fn no_warning_line_when_the_daemon_matches() {
        let mut s = snap();
        s.daemon = Some(crate::model::proto::DaemonInfo::current());
        let text = screen(&App::new(s));
        assert!(!text.contains('⚠'), "{text}");
    }

    #[test]
    fn detail_overlay_shows_description() {
        // the detail overlay must surface the description under a Description
        // section (here the task already has one, as it would post-handoff).
        let mut app = App::new(snap_detail());
        app.on_key(crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE));
        let backend = TestBackend::new(160, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &app, None)).unwrap();
        let text: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Description:"), "detail overlay should label the description");
        // the seeded body is the `# Buy milk` heading line
        assert!(text.contains("# Buy milk"), "detail overlay should render description prose");
    }

    #[test]
    fn edit_description_overlay_renders_editor_with_seeded_text_and_hint() {
        use crate::model::TaskId;
        let mut s = snap_detail(); // task-0001 with a seeded description ("# Buy milk\n")
        s.descriptions.insert(TaskId::new(1), "# Buy milk\nbody text".into());
        let mut app = App::new(s);
        app.on_key(crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE)); // Detail
        app.on_key(crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Char('e'), crossterm::event::KeyModifiers::NONE)); // EditDescription
        let backend = TestBackend::new(160, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &app, None)).unwrap();
        let text: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("body text"), "editor should show the seeded description");
        assert!(text.contains("Enter save"), "overlay should hint how to save");
    }

    #[test]
    fn renders_columns_and_card_titles() {
        let app = App::new(snap());
        let backend = TestBackend::new(160, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &app, None)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Todo"), "missing column title Todo");
        assert!(text.contains("Doing"), "missing column title Doing");
        assert!(text.contains("Buy milk"), "missing card title");
    }

    #[test]
    fn spinner_frames_index_their_tables_and_wrap() {
        assert_eq!(comet_frame(0), '⠁');
        assert_eq!(comet_frame(7), '⠹');
        assert_eq!(comet_frame(8), '⢹');
        assert_eq!(comet_frame(16), comet_frame(0)); // wraps
        assert_eq!(breathing_frame(0), '·');
        assert_eq!(breathing_frame(8), '●');
        assert_eq!(breathing_frame(16), breathing_frame(0)); // wraps
    }

    #[test]
    fn both_spinners_share_one_loop_length() {
        // One full breath takes exactly as long as one comet revolution.
        assert_eq!(BREATHING.len(), COMET.len());
    }

    /// The card's leading icon cell, as rendered before the title.
    fn icon_before_title(text: &str) -> Option<char> {
        let at = text.find(" Buy milk")?;
        text[..at].chars().last()
    }

    fn render_with_phase(phase: crate::model::AgentPhase) -> String {
        use crate::model::proto::SessionView;
        use crate::model::TaskId;
        let mut s = snap(); // card "Buy milk" (task-0001) in inbox
        s.sessions = vec![SessionView { task: TaskId::new(1), phase }];
        let app = App::new(s);
        let backend = TestBackend::new(160, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &app, None)).unwrap();
        terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn renders_warning_icon_for_needs_human_phases() {
        for phase in [crate::model::AgentPhase::WaitingHuman, crate::model::AgentPhase::Idle, crate::model::AgentPhase::Failed] {
            let text = render_with_phase(phase);
            assert!(text.contains("Buy milk"), "{phase:?}: title missing");
            assert!(text.contains(WARNING), "{phase:?}: warning icon missing");
        }
    }

    #[test]
    fn renders_warning_icon_for_interrupted() {
        // An agent the machine killed needs a human to resume it — same class of
        // attention as an idle prompt, and definitely not a spinner.
        let text = render_with_phase(crate::model::AgentPhase::Interrupted);
        assert!(text.contains(WARNING), "interrupted must warn");
        assert!(!text.contains(comet_frame(0)), "interrupted must not spin");
    }

    #[test]
    fn renders_breathing_spinner_for_working() {
        let text = render_with_phase(crate::model::AgentPhase::Working);
        assert!(text.contains("Buy milk"));
        assert_eq!(icon_before_title(&text), Some(breathing_frame(0)), "working breathes");
        assert!(!text.contains(comet_frame(0)), "working must not show the comet");
        assert!(!text.contains(WARNING), "working must not show the warning icon");
    }

    #[test]
    fn renders_comet_spinner_for_background() {
        let text = render_with_phase(crate::model::AgentPhase::Background);
        assert!(text.contains("Buy milk"));
        assert_eq!(icon_before_title(&text), Some(comet_frame(0)), "background shows the comet");
        assert!(!text.contains(WARNING), "background must not show the warning icon");
    }

    #[test]
    fn renders_no_status_icon_when_done() {
        let text = render_with_phase(crate::model::AgentPhase::Exited);
        assert!(text.contains("Buy milk"));
        assert!(!text.contains(WARNING), "done must not warn");
        assert!(!text.contains(comet_frame(8)), "done must not spin"); // ⢹ is spinner-only
        assert_eq!(icon_before_title(&text), Some(' '), "done has no icon");
    }

    #[test]
    fn terminal_mode_renders_pty_popup_with_session_title() {
        use crate::model::proto::SessionView;
        use crate::model::{AgentPhase, TaskId};
        let mut s = snap();
        s.sessions = vec![SessionView { task: TaskId::new(1), phase: AgentPhase::Working }];
        let mut app = App::new(s);
        app.enter_terminal();

        let mut parser = tui_term::vt100::Parser::new(24, 80, 0);
        parser.process(b"live-shell-output");

        let backend = TestBackend::new(160, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &app, Some(parser.screen()))).unwrap();
        let text: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("live-shell-output"), "should render live PTY screen contents");
        assert!(text.contains("task-0001: Buy milk"), "popup title should show the task title");
    }

    #[test]
    fn terminal_popup_title_falls_back_to_session_name_for_an_unknown_task() {
        use crate::model::TaskId;
        let app = App::new(snap());
        assert_eq!(
            terminal_popup_title(&app, TaskId::new(99)),
            "kanban-task-0099"
        );
    }
}
