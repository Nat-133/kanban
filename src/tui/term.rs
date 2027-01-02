//! Embedded terminal popup: spawns a tmux session inside a PTY and renders it
//! as a `ratatui` overlay (see Phase 0 walking skeleton).

use std::io::{Read, Write};
use std::sync::{Arc, RwLock};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Borders, Clear};
use ratatui::Frame;
use tokio::sync::mpsc::UnboundedSender;
use tui_term::vt100::{Callbacks, Parser, Screen};
use tui_term::widget::PseudoTerminal;

use crate::model::terminal::SessionName;
use crate::model::TaskId;

/// A command running inside a pseudo-terminal whose output is parsed into a
/// shared `vt100` screen. A background thread drains the PTY into the parser so
/// the render loop can snapshot the screen each frame.
pub struct TermSession {
    /// The task whose terminal this is attached to. `None` for sessions spawned
    /// directly via [`TermSession::spawn`].
    task: Option<TaskId>,
    parser: Arc<RwLock<Parser<Clipboard>>>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    size: (u16, u16),
    /// Whether the `Ctrl+G` prefix is currently armed (awaiting a command key).
    pub prefix_armed: bool,
}

impl TermSession {
    /// Attach to `task`'s tmux session inside a PTY. `$TMUX` is removed so
    /// the attach works even when the kanban TUI itself runs inside tmux.
    ///
    /// `$TERM` is set to [`POPUP_TERM`] instead of being inherited. The
    /// terminal reading this PTY is our `vt100` parser, not the outer
    /// terminal, so tmux must not use capabilities `vt100` lacks. With an
    /// inherited `xterm-ghostty`, tmux scrolls one of two side-by-side panes
    /// using left/right margins (DECSLRM), which `vt100` ignores. The scroll
    /// then hits full rows and drags the neighbouring pane along.
    pub fn attach(
        task: TaskId,
        rows: u16,
        cols: u16,
        redraw: UnboundedSender<()>,
    ) -> anyhow::Result<Self> {
        let argv = tmux_attach_argv(&SessionName::for_task(task));
        let mut cmd = CommandBuilder::new(&argv[0]);
        cmd.args(&argv[1..]);
        cmd.env_remove("TMUX");
        cmd.env("TERM", POPUP_TERM);
        Self::build(cmd, Some(task), rows, cols, redraw)
    }

    /// Spawn an arbitrary command in a fresh PTY. Primarily for tests; real use
    /// goes through [`TermSession::attach`].
    pub fn spawn(
        cmd: CommandBuilder,
        rows: u16,
        cols: u16,
        redraw: UnboundedSender<()>,
    ) -> anyhow::Result<Self> {
        Self::build(cmd, None, rows, cols, redraw)
    }

    fn build(
        cmd: CommandBuilder,
        task: Option<TaskId>,
        rows: u16,
        cols: u16,
        redraw: UnboundedSender<()>,
    ) -> anyhow::Result<Self> {
        let pair = native_pty_system().openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let child = pair.slave.spawn_command(cmd)?;
        // Drop the slave so the master sees EOF once the child exits.
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let parser = Arc::new(RwLock::new(Parser::new_with_callbacks(
            rows,
            cols,
            0,
            Clipboard::default(),
        )));

        let sink = Arc::clone(&parser);
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut p) = sink.write() {
                            p.process(&buf[..n]);
                        }
                        // Wake the render loop; ignore a closed receiver.
                        let _ = redraw.send(());
                    }
                }
            }
        });

        Ok(Self {
            task,
            parser,
            writer,
            child,
            master: pair.master,
            size: (rows, cols),
            prefix_armed: false,
        })
    }

    /// The shared parser, for rendering the screen each frame.
    pub fn parser(&self) -> &Arc<RwLock<Parser<Clipboard>>> {
        &self.parser
    }

    /// Take the clipboard copies the inner session has asked for since the
    /// last call, each already encoded as an OSC 52 sequence for the outer
    /// terminal. See [`Clipboard`].
    pub fn take_clipboard(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.parser.write().unwrap().callbacks_mut().pending)
    }

    /// The task this terminal belongs to (`None` if spawned directly).
    pub fn task(&self) -> Option<TaskId> {
        self.task
    }

    /// Write bytes (typically encoded keystrokes) to the PTY.
    pub fn write_input(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(bytes)?;
        self.writer.flush()
    }

    /// Whether the child process is still running.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Resize the PTY and the parser's screen to `rows`×`cols`.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        if (rows, cols) == self.size {
            return;
        }
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        if let Ok(mut p) = self.parser.write() {
            p.screen_mut().set_size(rows, cols);
        }
        self.size = (rows, cols);
    }

    /// The current visible screen contents as plain text.
    pub fn screen_text(&self) -> String {
        self.parser.read().unwrap().screen().contents()
    }
}

impl Drop for TermSession {
    fn drop(&mut self) {
        // Killing the attach client detaches it; the tmux session persists.
        let _ = self.child.kill();
    }
}

/// Collects the clipboard copies (OSC 52) that the inner tmux client sends.
///
/// tmux (with `set-clipboard on`) sends a copy to its client terminal as
/// OSC 52. Here that terminal is our `vt100` parser, which has no clipboard,
/// so the copy would be lost. The copies are queued instead, and the run loop
/// writes them to the outer terminal between frames (see
/// [`TermSession::take_clipboard`]), which puts them on the system clipboard.
/// They are not written from the PTY reader thread, because the bytes could
/// land in the middle of a frame being drawn.
///
/// Reading the clipboard (`OSC 52 ; ? `) is not forwarded: the popup would have
/// to route the reply back to the right client, and tmux doesn't need it.
#[derive(Debug, Default)]
pub struct Clipboard {
    pending: Vec<Vec<u8>>,
}

impl Callbacks for Clipboard {
    fn copy_to_clipboard(&mut self, _: &mut Screen, ty: &[u8], data: &[u8]) {
        self.pending.push(encode_osc52(ty, data));
    }
}

/// The OSC 52 sequence that sets clipboard `ty` to `data` (already base64, as
/// `vt100` passes it). An empty selector means the clipboard (`c`) to xterm
/// and tmux; it is spelled out for terminals that don't treat it that way.
pub fn encode_osc52(ty: &[u8], data: &[u8]) -> Vec<u8> {
    let ty: &[u8] = if ty.is_empty() { b"c" } else { ty };
    let mut bytes = b"\x1b]52;".to_vec();
    bytes.extend_from_slice(ty);
    bytes.push(b';');
    bytes.extend_from_slice(data);
    bytes.push(b'\x07');
    bytes
}

/// A `Rect` sized to `pct_x`% of `area`'s width and `pct_y`% of its height,
/// centered inside `area`. Used to size the terminal popup (90×90).
pub fn centered_rect_pct(pct_x: u16, pct_y: u16, area: Rect) -> Rect {
    let width = area.width.saturating_mul(pct_x) / 100;
    let height = area.height.saturating_mul(pct_y) / 100;
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect { x, y, width, height }
}

/// Draw the embedded terminal as a centered 90×90 popup over `area`: clears the
/// background, then renders `screen` inside a bordered block titled `title`.
pub fn render_terminal_popup(f: &mut Frame, area: Rect, screen: &tui_term::vt100::Screen, title: &str) {
    let popup = centered_rect_pct(90, 90, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(
            " {title} — Ctrl+G q to close, r to re-hand off, n/p for the next blocked card "
        ));
    let term = PseudoTerminal::new(screen).block(block);
    f.render_widget(Clear, popup);
    f.render_widget(term, popup);
}

/// What the terminal popup should do with a key (after `Ctrl+G` prefix logic).
#[derive(Debug, Clone, PartialEq)]
pub enum TermAction {
    /// Write these bytes to the PTY.
    Forward(Vec<u8>),
    /// Close the popup and return to the board.
    Close,
    /// Detach the popup and re-attach full-screen (the fallback path).
    Fullscreen,
    /// Hand the task off again into the same conversation (fresh hooks and
    /// handoff, `--resume`d transcript), then re-attach.
    Rehandoff,
    /// Mark the task done: its card goes to `done` and its terminal is torn down.
    Done,
    /// Re-attach the popup to the next (`+1`) or previous (`-1`) session that is
    /// blocked on a human.
    JumpBlocked(isize),
    /// Swallow the key (e.g. it just armed the prefix, or was unrecognised).
    None,
}

/// Translate a key event into the bytes to write to the PTY, or `None` for keys
/// we don't forward.
///
/// Every key is written as one CSI sequence, `ESC [ <number> ; <m> <final>`,
/// built from the event exactly as crossterm reports it, with no
/// reinterpretation of shift or keyboard layout. Crossterm already normalises
/// the outer terminal's input (kitty or legacy) into the same `KeyEvent`, so
/// this works whatever the outer terminal speaks. The PTY's reader is a
/// `tmux attach` client, which decodes these sequences and re-encodes each key
/// for its pane: legacy bytes, or CSI-u for apps that asked for extended keys.
///
/// The forms follow what tmux parses from its client (probed against 3.8):
/// - character keys use CSI-u, `ESC [ <codepoint> ; <m> u`, and the `; <m>`
///   field is mandatory: tmux does not parse `ESC [ 97 u`;
/// - functional keys use the xterm finals and must omit `; <m>` when
///   unmodified: tmux garbles `ESC [ 3 ; 1 ~`.
///
/// tmux speaks only this plain subset, not the kitty protocol's extras
/// (alternate keys, event types, private-use key codes).
pub fn encode_key(key: KeyEvent) -> Option<Vec<u8>> {
    let m = modifier_param(key.modifiers);
    let seq = match key_form(key.code)? {
        KeyForm::CsiU(cp) => format!("\x1b[{cp};{m}u"),
        KeyForm::Letter(f) if m == 1 => format!("\x1b[{f}"),
        KeyForm::Letter(f) => format!("\x1b[1;{m}{f}"),
        KeyForm::Ss3(f) if m == 1 => format!("\x1bO{f}"),
        KeyForm::Ss3(f) => format!("\x1b[1;{m}{f}"),
        KeyForm::Tilde(n) if m == 1 => format!("\x1b[{n}~"),
        KeyForm::Tilde(n) => format!("\x1b[{n};{m}~"),
    };
    Some(seq.into_bytes())
}

/// How a key is written on the wire; see [`encode_key`].
enum KeyForm {
    /// `ESC [ <codepoint> ; <m> u`.
    CsiU(u32),
    /// `ESC [ <final>`, or `ESC [ 1 ; <m> <final>` when modified.
    Letter(char),
    /// `ESC O <final>`, or `ESC [ 1 ; <m> <final>` when modified (F1–F4).
    Ss3(char),
    /// `ESC [ <number> ~`, or `ESC [ <number> ; <m> ~` when modified.
    Tilde(u8),
}

/// The wire form of each key we forward, or `None` for keys tmux has no
/// encoding for (keypad, media, modifier-only, …).
fn key_form(code: KeyCode) -> Option<KeyForm> {
    use KeyForm::*;
    Some(match code {
        KeyCode::Char(c) => CsiU(c as u32),
        KeyCode::Enter => CsiU(13),
        KeyCode::Tab => CsiU(9),
        // Shift+Tab: crossterm reports SHIFT alongside it, which supplies the `2`.
        KeyCode::BackTab => CsiU(9),
        KeyCode::Esc => CsiU(27),
        KeyCode::Backspace => CsiU(127),
        KeyCode::Up => Letter('A'),
        KeyCode::Down => Letter('B'),
        KeyCode::Right => Letter('C'),
        KeyCode::Left => Letter('D'),
        KeyCode::Home => Letter('H'),
        KeyCode::End => Letter('F'),
        KeyCode::Insert => Tilde(2),
        KeyCode::Delete => Tilde(3),
        KeyCode::PageUp => Tilde(5),
        KeyCode::PageDown => Tilde(6),
        KeyCode::F(1) => Ss3('P'),
        KeyCode::F(2) => Ss3('Q'),
        KeyCode::F(3) => Ss3('R'),
        KeyCode::F(4) => Ss3('S'),
        KeyCode::F(5) => Tilde(15),
        KeyCode::F(6) => Tilde(17),
        KeyCode::F(7) => Tilde(18),
        KeyCode::F(8) => Tilde(19),
        KeyCode::F(9) => Tilde(20),
        KeyCode::F(10) => Tilde(21),
        KeyCode::F(11) => Tilde(23),
        KeyCode::F(12) => Tilde(24),
        _ => return None,
    })
}

/// The xterm/kitty modifier parameter: 1 + shift(1) + alt(2) + ctrl(4) + super(8).
fn modifier_param(mods: KeyModifiers) -> u8 {
    [
        (KeyModifiers::SHIFT, 1),
        (KeyModifiers::ALT, 2),
        (KeyModifiers::CONTROL, 4),
        (KeyModifiers::SUPER, 8),
    ]
    .iter()
    .filter(|(flag, _)| mods.contains(*flag))
    .fold(1, |m, (_, bit)| m + bit)
}

/// Forward `key` to the PTY, or swallow it if it has no encoding.
fn forward(key: KeyEvent) -> TermAction {
    match encode_key(key) {
        Some(bytes) => TermAction::Forward(bytes),
        None => TermAction::None,
    }
}

/// Apply the `Ctrl+G` prefix state machine. Given whether the prefix is armed
/// and the next key, return the new armed state and the action to take.
pub fn handle_prefixed_key(armed: bool, key: KeyEvent) -> (bool, TermAction) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let is_prefix = ctrl && matches!(key.code, KeyCode::Char('g'));

    if armed {
        // The prefix is armed: interpret the next key as a popup command.
        match key.code {
            // Doubling the prefix sends a literal Ctrl+G to the inner session.
            KeyCode::Char('g') if ctrl => (false, forward(key)),
            KeyCode::Char('q') | KeyCode::Esc => (false, TermAction::Close),
            KeyCode::Char('T') => (false, TermAction::Fullscreen),
            KeyCode::Char('r') => (false, TermAction::Rehandoff),
            KeyCode::Char('d') => (false, TermAction::Done),
            KeyCode::Char('n') => (false, TermAction::JumpBlocked(1)),
            KeyCode::Char('p') => (false, TermAction::JumpBlocked(-1)),
            // Unrecognised command: disarm and swallow.
            _ => (false, TermAction::None),
        }
    } else if is_prefix {
        // Arm the prefix and swallow this key.
        (true, TermAction::None)
    } else {
        // Ordinary key: forward to the PTY if we know how to encode it.
        (false, forward(key))
    }
}

/// Inner PTY dimensions `(rows, cols)` for a 90×90 popup over a `width`×`height`
/// terminal, accounting for the 1-cell border on each side.
pub fn popup_pty_size(width: u16, height: u16) -> (u16, u16) {
    let popup = centered_rect_pct(90, 90, Rect::new(0, 0, width, height));
    let rows = popup.height.saturating_sub(2).max(1);
    let cols = popup.width.saturating_sub(2).max(1);
    (rows, cols)
}

/// The popup's inner area (inside the border) for a `width`×`height` terminal —
/// the region whose cells correspond 1:1 to the PTY screen.
pub fn popup_inner_rect(width: u16, height: u16) -> Rect {
    let popup = centered_rect_pct(90, 90, Rect::new(0, 0, width, height));
    Rect {
        x: popup.x + 1,
        y: popup.y + 1,
        width: popup.width.saturating_sub(2),
        height: popup.height.saturating_sub(2),
    }
}

/// Translate an absolute terminal cell into a 0-based `(col, row)` inside the
/// popup's inner area, or `None` if the cell falls outside it (on the border or
/// on the board behind the popup).
pub fn mouse_cell(width: u16, height: u16, col: u16, row: u16) -> Option<(u16, u16)> {
    let inner = popup_inner_rect(width, height);
    let in_x = col >= inner.x && col < inner.x + inner.width;
    let in_y = row >= inner.y && row < inner.y + inner.height;
    (in_x && in_y).then(|| (col - inner.x, row - inner.y))
}

/// The xterm button code for a mouse event kind, before modifier bits.
/// `None` for kinds the protocol has no encoding for.
fn button_code(kind: MouseEventKind) -> Option<u8> {
    let base = |b: MouseButton| match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    match kind {
        MouseEventKind::Down(b) => Some(base(b)),
        // In the legacy encoding a release is always button 3; SGR keeps the
        // real button and signals the release with a trailing `m` instead.
        MouseEventKind::Up(b) => Some(base(b)),
        // Motion sets bit 5 (32) on top of the held button, or of 3 when none is.
        MouseEventKind::Drag(b) => Some(base(b) + 32),
        MouseEventKind::Moved => Some(3 + 32),
        MouseEventKind::ScrollUp => Some(64),
        MouseEventKind::ScrollDown => Some(65),
        MouseEventKind::ScrollLeft => Some(66),
        MouseEventKind::ScrollRight => Some(67),
    }
}

/// Whether `mode` asks for this kind of event at all. Forwarding a release or a
/// motion to an app that only enabled press reporting would confuse it.
fn mode_wants(mode: tui_term::vt100::MouseProtocolMode, kind: MouseEventKind) -> bool {
    use tui_term::vt100::MouseProtocolMode as M;
    match kind {
        MouseEventKind::Down(_)
        | MouseEventKind::ScrollUp
        | MouseEventKind::ScrollDown
        | MouseEventKind::ScrollLeft
        | MouseEventKind::ScrollRight => mode != M::None,
        MouseEventKind::Up(_) => matches!(m_rank(mode), 2..=4),
        MouseEventKind::Drag(_) => matches!(m_rank(mode), 3..=4),
        MouseEventKind::Moved => m_rank(mode) == 4,
    }
}

/// Ordinal for a mouse mode, so the reporting levels can be compared.
fn m_rank(mode: tui_term::vt100::MouseProtocolMode) -> u8 {
    use tui_term::vt100::MouseProtocolMode as M;
    match mode {
        M::None => 0,
        M::Press => 1,
        M::PressRelease => 2,
        M::ButtonMotion => 3,
        M::AnyMotion => 4,
    }
}

/// Encode a mouse event at 0-based inner-screen cell `(col, row)` as the bytes
/// the inner application expects, given the mouse protocol it enabled. Returns
/// `None` when the event should not be reported: mouse handling is off, the
/// mode doesn't cover this kind of event, or the legacy encoding cannot express
/// the coordinates.
pub fn encode_mouse(
    ev: MouseEvent,
    col: u16,
    row: u16,
    mode: tui_term::vt100::MouseProtocolMode,
    encoding: tui_term::vt100::MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    use tui_term::vt100::MouseProtocolEncoding as E;

    if !mode_wants(mode, ev.kind) {
        return None;
    }
    let mut button = button_code(ev.kind)?;
    if ev.modifiers.contains(KeyModifiers::SHIFT) {
        button += 4;
    }
    if ev.modifiers.contains(KeyModifiers::ALT) {
        button += 8;
    }
    if ev.modifiers.contains(KeyModifiers::CONTROL) {
        button += 16;
    }

    // The wire protocol is 1-based.
    let (x, y) = (col + 1, row + 1);
    match encoding {
        E::Sgr => {
            let final_byte = if matches!(ev.kind, MouseEventKind::Up(_)) { 'm' } else { 'M' };
            Some(format!("\x1b[<{button};{x};{y}{final_byte}").into_bytes())
        }
        // The legacy (and UTF-8) encodings carry each field in a single byte
        // offset by 32, so they cannot express a coordinate past 223.
        E::Default | E::Utf8 => {
            if matches!(ev.kind, MouseEventKind::Up(_)) {
                // No per-button releases here: 3 means "some button came up".
                button = 3 + (button & !3);
            }
            if x > 223 || y > 223 {
                return None;
            }
            Some(vec![0x1b, b'[', b'M', 32 + button, 32 + x as u8, 32 + y as u8])
        }
    }
}

/// The bytes for pasting `text` into the inner session as one paste. The
/// markers are sent whatever the pane app's paste mode: the popup always talks
/// to tmux, which strips them for an app that didn't ask for them.
pub fn encode_paste(text: &str) -> Vec<u8> {
    let mut bytes = b"\x1b[200~".to_vec();
    // An end marker inside the payload would end the paste early, leaving the
    // rest to be read as keystrokes.
    bytes.extend_from_slice(text.replace("\x1b[201~", "").as_bytes());
    bytes.extend_from_slice(b"\x1b[201~");
    bytes
}

/// The `$TERM` the popup's tmux client sees: what the `vt100` parser can
/// render. `xterm-256color` has no left/right margin capability, so tmux redraws
/// lines instead of using DECSLRM.
pub const POPUP_TERM: &str = "xterm-256color";

/// The argv for attaching to a task's tmux session from the popup.
///
/// `-T RGB` tells this client the terminal takes 24-bit colour, which
/// `vt100` renders but [`POPUP_TERM`]'s terminfo doesn't advertise. Without
/// it tmux would reduce colours to the 256-colour palette.
pub fn tmux_attach_argv(session: &SessionName) -> Vec<String> {
    ["tmux", "-T", "RGB", "attach", "-t", &session.target()]
        .map(String::from)
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn paste_is_wrapped_in_markers() {
        assert_eq!(
            encode_paste("one\ntwo"),
            b"\x1b[200~one\ntwo\x1b[201~".to_vec()
        );
    }

    #[test]
    fn paste_payload_cannot_end_its_own_bracket() {
        assert_eq!(
            encode_paste("a\x1b[201~b"),
            b"\x1b[200~ab\x1b[201~".to_vec()
        );
    }

    fn k(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    /// Every case as `(key, expected bytes)`. Expected values are the forms
    /// tmux 3.8 was observed to parse from its client (see `encode_key`).
    #[test]
    fn encode_key_table() {
        use KeyCode::*;
        let none = KeyModifiers::NONE;
        let shift = KeyModifiers::SHIFT;
        let alt = KeyModifiers::ALT;
        let ctl = KeyModifiers::CONTROL;
        let cases: &[(KeyEvent, &[u8])] = &[
            // Character keys: CSI-u, modifier field always present.
            (k(Char('a'), none), b"\x1b[97;1u"),
            (k(Char('A'), shift), b"\x1b[65;2u"),
            (k(Char('é'), none), b"\x1b[233;1u"),
            (k(Enter, none), b"\x1b[13;1u"),
            (k(Enter, shift), b"\x1b[13;2u"),
            (k(Esc, none), b"\x1b[27;1u"),
            (k(Tab, none), b"\x1b[9;1u"),
            (k(BackTab, shift), b"\x1b[9;2u"),
            (k(Backspace, none), b"\x1b[127;1u"),
            (k(Backspace, alt), b"\x1b[127;3u"),
            (k(Char('c'), ctl), b"\x1b[99;5u"),
            // Ctrl+6 / Ctrl+^ as reported, with or without SHIFT: tmux
            // turns each into 0x1e (Ctrl-^), not 0x16 (Ctrl-V) as before.
            (k(Char('6'), ctl), b"\x1b[54;5u"),
            (k(Char('^'), ctl), b"\x1b[94;5u"),
            (k(Char('^'), ctl | shift), b"\x1b[94;6u"),
            (k(Char(' '), ctl), b"\x1b[32;5u"),
            (k(Char('x'), alt), b"\x1b[120;3u"),
            (k(Char('x'), ctl | alt), b"\x1b[120;7u"),
            // Functional keys: bare form when unmodified.
            (k(Up, none), b"\x1b[A"),
            (k(Left, ctl), b"\x1b[1;5D"),
            (k(Right, alt), b"\x1b[1;3C"),
            (k(Home, none), b"\x1b[H"),
            (k(End, none), b"\x1b[F"),
            (k(End, shift), b"\x1b[1;2F"),
            (k(Insert, none), b"\x1b[2~"),
            (k(Delete, none), b"\x1b[3~"),
            (k(Delete, ctl), b"\x1b[3;5~"),
            (k(PageUp, none), b"\x1b[5~"),
            (k(PageDown, none), b"\x1b[6~"),
            (k(F(1), none), b"\x1bOP"),
            (k(F(1), shift), b"\x1b[1;2P"),
            (k(F(4), none), b"\x1bOS"),
            (k(F(5), none), b"\x1b[15~"),
            (k(F(5), ctl), b"\x1b[15;5~"),
            (k(F(12), none), b"\x1b[24~"),
        ];
        for (key, want) in cases {
            assert_eq!(
                encode_key(*key).as_deref(),
                Some(*want),
                "{key:?} should encode as {:?}",
                String::from_utf8_lossy(want)
            );
        }
    }

    #[test]
    fn keys_without_an_encoding_are_dropped() {
        for code in [KeyCode::F(13), KeyCode::Null, KeyCode::CapsLock, KeyCode::Menu] {
            assert_eq!(encode_key(k(code, KeyModifiers::NONE)), None, "{code:?}");
        }
    }

    #[test]
    fn modifier_param_sums_the_xterm_bits() {
        assert_eq!(modifier_param(KeyModifiers::NONE), 1);
        assert_eq!(modifier_param(KeyModifiers::SHIFT), 2);
        assert_eq!(modifier_param(KeyModifiers::ALT), 3);
        assert_eq!(modifier_param(KeyModifiers::CONTROL), 5);
        assert_eq!(modifier_param(KeyModifiers::SUPER), 9);
        assert_eq!(modifier_param(KeyModifiers::all()), 16);
    }

    #[test]
    fn shift_enter_is_forwarded_through_the_prefix_machine() {
        let (armed, action) =
            handle_prefixed_key(false, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert!(!armed);
        assert_eq!(action, TermAction::Forward(b"\x1b[13;2u".to_vec()));
    }

    #[test]
    fn prefixed_r_asks_for_a_rehandoff() {
        assert_eq!(handle_prefixed_key(true, key('r')), (false, TermAction::Rehandoff));
    }

    #[test]
    fn prefixed_d_marks_the_task_done() {
        assert_eq!(handle_prefixed_key(true, key('d')), (false, TermAction::Done));
    }

    #[test]
    fn prefixed_n_and_p_jump_between_blocked_sessions() {
        assert_eq!(handle_prefixed_key(true, key('n')), (false, TermAction::JumpBlocked(1)));
        assert_eq!(handle_prefixed_key(true, key('p')), (false, TermAction::JumpBlocked(-1)));
    }

    #[test]
    fn an_unprefixed_r_still_types_into_the_session() {
        assert_eq!(handle_prefixed_key(false, key('r')), (false, TermAction::Forward(b"\x1b[114;1u".to_vec())));
    }

    #[test]
    fn prefix_arms_on_ctrl_g_and_swallows() {
        let (armed, act) = handle_prefixed_key(false, ctrl('g'));
        assert!(armed);
        assert_eq!(act, TermAction::None);
    }

    #[test]
    fn unprefixed_key_is_forwarded() {
        let (armed, act) = handle_prefixed_key(false, key('x'));
        assert!(!armed);
        assert_eq!(act, TermAction::Forward(b"\x1b[120;1u".to_vec()));
    }

    #[test]
    fn prefix_then_q_closes() {
        let (armed, act) = handle_prefixed_key(true, key('q'));
        assert!(!armed);
        assert_eq!(act, TermAction::Close);
    }

    #[test]
    fn prefix_then_capital_t_goes_fullscreen() {
        let (_, act) = handle_prefixed_key(true, key('T'));
        assert_eq!(act, TermAction::Fullscreen);
    }

    #[test]
    fn prefix_then_ctrl_g_forwards_a_literal_ctrl_g() {
        let (armed, act) = handle_prefixed_key(true, ctrl('g'));
        assert!(!armed);
        assert_eq!(act, TermAction::Forward(b"\x1b[103;5u".to_vec()));
    }

    #[test]
    fn popup_pty_size_subtracts_the_border() {
        // 100×100 terminal → 90×90 popup → 88×88 inner area.
        assert_eq!(popup_pty_size(100, 100), (88, 88));
    }

    #[test]
    fn tmux_attach_argv_targets_named_session() {
        assert_eq!(
            tmux_attach_argv(&SessionName::for_task(TaskId::new(1))),
            vec!["tmux", "-T", "RGB", "attach", "-t", "=kanban-task-0001"]
        );
    }

    #[test]
    fn centered_rect_pct_90_in_100x100_is_inset_by_5() {
        let area = Rect::new(0, 0, 100, 100);
        let r = centered_rect_pct(90, 90, area);
        assert_eq!(r, Rect::new(5, 5, 90, 90));
    }

    #[test]
    fn popup_renders_screen_contents_and_titled_border() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut parser = tui_term::vt100::Parser::new(24, 80, 0);
        parser.process(b"hello-pty");

        let backend = TestBackend::new(100, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| render_terminal_popup(f, f.area(), parser.screen(), "kanban-task-0001"))
            .unwrap();

        let text: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("hello-pty"), "popup should display PTY output");
        assert!(text.contains("kanban-task-0001"), "popup border should show the session title");
    }

    use tui_term::vt100::{MouseProtocolEncoding as Enc, MouseProtocolMode as Mode};

    fn mouse(kind: MouseEventKind) -> MouseEvent {
        MouseEvent { kind, column: 0, row: 0, modifiers: KeyModifiers::NONE }
    }

    /// Encode at inner cell (0,0) with the given protocol, as a string.
    fn enc(kind: MouseEventKind, mode: Mode, encoding: Enc) -> Option<String> {
        encode_mouse(mouse(kind), 0, 0, mode, encoding)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    #[test]
    fn sgr_wheel_up_and_down_are_buttons_64_and_65() {
        assert_eq!(
            enc(MouseEventKind::ScrollUp, Mode::PressRelease, Enc::Sgr).as_deref(),
            Some("\x1b[<64;1;1M")
        );
        assert_eq!(
            enc(MouseEventKind::ScrollDown, Mode::PressRelease, Enc::Sgr).as_deref(),
            Some("\x1b[<65;1;1M")
        );
    }

    #[test]
    fn sgr_coordinates_are_one_based() {
        let ev = mouse(MouseEventKind::ScrollUp);
        let bytes = encode_mouse(ev, 4, 9, Mode::PressRelease, Enc::Sgr).unwrap();
        assert_eq!(String::from_utf8_lossy(&bytes), "\x1b[<64;5;10M");
    }

    #[test]
    fn sgr_release_keeps_the_button_and_ends_with_lowercase_m() {
        assert_eq!(
            enc(MouseEventKind::Up(MouseButton::Right), Mode::PressRelease, Enc::Sgr).as_deref(),
            Some("\x1b[<2;1;1m")
        );
    }

    #[test]
    fn sgr_drag_sets_the_motion_bit() {
        assert_eq!(
            enc(MouseEventKind::Drag(MouseButton::Left), Mode::ButtonMotion, Enc::Sgr).as_deref(),
            Some("\x1b[<32;1;1M")
        );
    }

    #[test]
    fn modifier_bits_are_added_to_the_button() {
        let ev = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            // shift 4 + alt 8 + ctrl 16 = 28.
            modifiers: KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL,
        };
        let bytes = encode_mouse(ev, 0, 0, Mode::Press, Enc::Sgr).unwrap();
        assert_eq!(String::from_utf8_lossy(&bytes), "\x1b[<28;1;1M");
    }

    #[test]
    fn default_encoding_offsets_every_field_by_32() {
        let ev = mouse(MouseEventKind::ScrollDown);
        let bytes = encode_mouse(ev, 2, 3, Mode::PressRelease, Enc::Default).unwrap();
        assert_eq!(bytes, vec![0x1b, b'[', b'M', 32 + 65, 32 + 3, 32 + 4]);
    }

    #[test]
    fn default_encoding_reports_release_as_button_3() {
        let ev = mouse(MouseEventKind::Up(MouseButton::Right));
        let bytes = encode_mouse(ev, 0, 0, Mode::PressRelease, Enc::Default).unwrap();
        assert_eq!(bytes[3], 32 + 3);
    }

    #[test]
    fn default_encoding_drops_coordinates_past_223() {
        let ev = mouse(MouseEventKind::Down(MouseButton::Left));
        assert!(encode_mouse(ev, 223, 0, Mode::Press, Enc::Default).is_none());
        // The last expressible column still encodes.
        assert!(encode_mouse(ev, 222, 0, Mode::Press, Enc::Default).is_some());
    }

    #[test]
    fn mouse_off_forwards_nothing() {
        assert_eq!(enc(MouseEventKind::ScrollUp, Mode::None, Enc::Sgr), None);
    }

    #[test]
    fn press_only_mode_drops_release_and_motion() {
        assert_eq!(enc(MouseEventKind::Up(MouseButton::Left), Mode::Press, Enc::Sgr), None);
        assert_eq!(enc(MouseEventKind::Drag(MouseButton::Left), Mode::Press, Enc::Sgr), None);
        assert!(enc(MouseEventKind::Down(MouseButton::Left), Mode::Press, Enc::Sgr).is_some());
    }

    #[test]
    fn button_motion_mode_drops_buttonless_movement() {
        assert_eq!(enc(MouseEventKind::Moved, Mode::ButtonMotion, Enc::Sgr), None);
        assert_eq!(
            enc(MouseEventKind::Moved, Mode::AnyMotion, Enc::Sgr).as_deref(),
            Some("\x1b[<35;1;1M")
        );
    }

    #[test]
    fn mouse_cell_maps_the_inner_areas_top_left_to_origin() {
        // 100×100 terminal → popup at (5,5) 90×90 → inner area at (6,6) 88×88.
        assert_eq!(popup_inner_rect(100, 100), Rect::new(6, 6, 88, 88));
        assert_eq!(mouse_cell(100, 100, 6, 6), Some((0, 0)));
        assert_eq!(mouse_cell(100, 100, 93, 93), Some((87, 87)));
    }

    #[test]
    fn mouse_cell_rejects_the_border_and_the_board_behind_it() {
        // The popup's own border row/column…
        assert_eq!(mouse_cell(100, 100, 5, 5), None);
        // …the first cell past the inner area…
        assert_eq!(mouse_cell(100, 100, 94, 93), None);
        // …and the board outside the popup entirely.
        assert_eq!(mouse_cell(100, 100, 0, 0), None);
    }

    fn sh(script: &str) -> portable_pty::CommandBuilder {
        let mut cmd = portable_pty::CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg(script);
        cmd
    }

    /// Poll `cond` up to ~2s, returning whether it became true.
    fn eventually(mut cond: impl FnMut() -> bool) -> bool {
        for _ in 0..100 {
            if cond() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn spawn_captures_command_output_into_screen() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let session = TermSession::spawn(sh("printf hello-from-pty"), 24, 80, tx).unwrap();
        assert!(
            eventually(|| session.screen_text().contains("hello-from-pty")),
            "PTY command output was not captured into the vt100 screen"
        );
    }

    #[test]
    fn spawn_signals_redraw_when_output_arrives() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _session = TermSession::spawn(sh("printf hi"), 24, 80, tx).unwrap();
        assert!(
            eventually(|| rx.try_recv().is_ok()),
            "reader thread should signal the redraw channel on output"
        );
    }

    #[test]
    fn write_input_reaches_the_command() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        // Read a line, then echo it back with a marker prefix.
        let mut session =
            TermSession::spawn(sh("read x; printf 'got:%s' \"$x\""), 24, 80, tx).unwrap();
        session.write_input(b"hello\n").unwrap();
        assert!(
            eventually(|| session.screen_text().contains("got:hello")),
            "input written to the PTY should reach the command"
        );
    }

    #[test]
    fn is_alive_becomes_false_after_command_exits() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut session = TermSession::spawn(sh("exit 0"), 24, 80, tx).unwrap();
        assert!(
            eventually(|| !session.is_alive()),
            "is_alive should report false once the command has exited"
        );
    }

    #[test]
    fn osc52_uses_the_clipboard_for_an_empty_selector() {
        assert_eq!(encode_osc52(b"", b"aGk="), b"\x1b]52;c;aGk=\x07".to_vec());
        assert_eq!(encode_osc52(b"p", b"aGk="), b"\x1b]52;p;aGk=\x07".to_vec());
    }

    #[test]
    fn inner_clipboard_copies_are_queued_for_the_outer_terminal() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        // OSC 52 as tmux sends it (ST-terminated), then as xterm apps send it
        // (BEL-terminated, no selector), around ordinary output.
        let session = TermSession::spawn(
            sh(r"printf 'a\033]52;c;aGk=\033\\b\033]52;;eW8=\007done'"),
            24,
            80,
            tx,
        )
        .unwrap();
        assert!(eventually(|| session.screen_text().contains("done")));
        assert_eq!(
            session.take_clipboard(),
            vec![
                b"\x1b]52;c;aGk=\x07".to_vec(),
                b"\x1b]52;c;eW8=\x07".to_vec()
            ]
        );
        assert!(session.take_clipboard().is_empty(), "copies are taken once");
        assert!(
            session.screen_text().contains("abdone"),
            "OSC 52 must not render"
        );
    }

    #[test]
    fn resize_updates_the_screen_dimensions() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut session = TermSession::spawn(sh("sleep 5"), 24, 80, tx).unwrap();
        session.resize(10, 40);
        assert_eq!(session.parser().read().unwrap().screen().size(), (10, 40));
    }
}
