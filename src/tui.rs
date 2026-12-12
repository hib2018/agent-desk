use crate::workspace::{self, NOTE_PATH, skill_name_char};
use crate::fx::{FxSession, HistoryMessage, PermissionRequest, PromptCancel, PromptEvent, SessionInfo, ToolUpdate, terminal_text};
use crate::{Message, Role};
use crossterm::{cursor::SetCursorStyle, execute};
use crossterm::event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::style::{Modifier, Style, Color};
use ratatui::widgets::{Block, Borders, Padding, Paragraph};
use ratatui::text::{Line, Span, Text};
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::{ControlFlow, Range};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn run_demo() -> io::Result<()> {
    run_screen(demo_messages(), None).map(|_| ())
}

enum ChatEvent {
    Started(PromptCancel),
    Text(String),
    Notice(String),
    Tool(ToolUpdate),
    Permission(PermissionRequest, mpsc::Sender<Option<usize>>),
    Done(Result<bool, String>),
    Sessions(Result<Vec<SessionInfo>, String>),
    Switched(Result<(String, Vec<HistoryMessage>), String>),
}

const SKILL_WARNING: &str = "skill discovery warning: candidate ";
const CONTEXT_NOTICE: &str = "[context] skill descriptions shortened: ";

#[derive(Default)]
struct ReplyFilter {
    pending: String,
    passthrough: bool,
}

impl ReplyFilter {
    fn push(&mut self, text: &str, mut emit: impl FnMut(ChatEvent) -> io::Result<()>) -> io::Result<()> {
        for piece in text.split_inclusive('\n') {
            let ends_line = piece.ends_with('\n');
            if self.passthrough {
                emit(ChatEvent::Text(piece.to_owned()))?;
            } else {
                self.pending.push_str(piece);
                let start = self.pending.trim_start_matches([' ', '\t']);
                // 本文は診断の接頭辞と一致する可能性がなくなった時点で描画へ渡す。
                let possible = [SKILL_WARNING, CONTEXT_NOTICE]
                    .iter()
                    .any(|prefix| prefix.starts_with(start) || start.starts_with(prefix));
                if !possible || self.pending.len() > 64 * 1024 {
                    emit(ChatEvent::Text(std::mem::take(&mut self.pending)))?;
                    self.passthrough = true;
                } else if ends_line {
                    if let Some(event) = self.finish() {
                        emit(event)?;
                    }
                }
            }
            if ends_line {
                self.passthrough = false;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Option<ChatEvent> {
        let line = std::mem::take(&mut self.pending);
        if line.is_empty() {
            return None;
        }
        let trimmed = line.trim_matches([' ', '\t', '\r', '\n']);
        let skill_warning = trimmed.starts_with(SKILL_WARNING)
            && trimmed.contains("was skipped because its linked skill directory could not be resolved to an authorized readable directory");
        let context_notice = trimmed.strip_prefix(CONTEXT_NOTICE)
            .and_then(|detail| detail.split_once("; source="))
            .is_some_and(|(count, source)| count.parse::<usize>().is_ok() && !source.is_empty());
        Some(if skill_warning || context_notice {
            ChatEvent::Notice(terminal_text(trimmed))
        } else {
            ChatEvent::Text(line)
        })
    }
}

#[test]
fn reply_filter_routes_only_known_diagnostics_across_chunks() {
    let mut filter = ReplyFilter::default();
    let mut reply = String::new();
    let mut notices = Vec::new();
    let mut collect = |event| {
        match event {
            ChatEvent::Text(text) => reply.push_str(&text),
            ChatEvent::Notice(text) => notices.push(text),
            _ => panic!("予期しないイベント"),
        }
        Ok(())
    };
    for part in [
        " skill disco",
        r#"very warning: candidate "terminal-browser" was skipped because its linked skill directory could not be resolved to an authorized readable directory"#,
        "\n[context] ordinary reply\n本文",
        "です。\n[context] skill descriptions shor",
        "tened: 2; source=compiled default",
    ] {
        filter.push(part, &mut collect).unwrap();
    }
    collect(filter.finish().unwrap()).unwrap();
    assert_eq!(reply, "[context] ordinary reply\n本文です。\n");
    assert_eq!(notices.len(), 2);
    assert!(notices[0].starts_with(SKILL_WARNING));
    assert_eq!(notices[1], "[context] skill descriptions shortened: 2; source=compiled default");
}

enum ChatRequest {
    Prompt(String),
    ListSessions,
    SwitchSession(Option<String>),
}

struct ChatConnection {
    requests: mpsc::Sender<ChatRequest>,
    initial_session: String,
    events: mpsc::Receiver<ChatEvent>,
    diagnostics: Diagnostics,
}

impl ChatConnection {
    fn send(&self, history: &mut Vec<Message>, text: String) -> io::Result<usize> {
        self.requests.send(ChatRequest::Prompt(text.clone())).map_err(io::Error::other)?;
        let id = history.len();
        history.push(Message { id, role: Role::User, text });
        Ok(id)
    }
}

struct Diagnostics {
    path: PathBuf,
    reader: File,
    start: u64,
}

impl Diagnostics {
    fn open() -> io::Result<(Self, File)> {
        let configured = std::env::var_os("AGENT_DESK_FX_LOG");
        let path = configured.as_ref().map_or_else(
            || {
                let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
                std::env::temp_dir().join(format!("agent-desk-fx-{}-{stamp}.log", std::process::id()))
            },
            PathBuf::from,
        );
        let mut options = OpenOptions::new();
        options.append(true).create(true).create_new(configured.is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let writer = options.open(&path)?;
        let start = writer.metadata()?.len();
        let reader = File::open(&path)?;
        Ok((Self { path, reader, start }, writer))
    }

    fn recent(&mut self) -> io::Result<String> {
        const LIMIT: u64 = 16 * 1024;
        let end = self.reader.metadata()?.len();
        let start = end.saturating_sub(LIMIT).max(self.start.min(end));
        self.reader.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        self.reader.by_ref().take(end - start).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).lines().map(terminal_text).collect::<Vec<_>>().join("\n"))
    }
}

fn record_tool(tools: &mut Vec<ToolUpdate>, update: ToolUpdate) {
    if let Some(tool) = tools.iter_mut().find(|tool| tool.id == update.id) {
        if update.title.is_some() {
            tool.title = update.title;
        }
        if update.target.is_some() {
            tool.target = update.target;
        }
        if update.kind.is_some() {
            tool.kind = update.kind;
        }
        if update.status.is_some() {
            tool.status = update.status;
        }
    } else {
        if tools.len() == 100 {
            tools.remove(0);
        }
        tools.push(update);
    }
}

#[test]
fn tool_status_updates_one_row_without_erasing_title() {
    let mut tools = Vec::new();
    record_tool(&mut tools, ToolUpdate {
        id: "one".into(), starts_call: true, title: Some("ファイルを読む".into()),
        kind: Some("read".into()), target: Some("src/tui.rs".into()), status: Some("in_progress".into()), diffs: None,
    });
    record_tool(&mut tools, ToolUpdate {
        id: "one".into(), starts_call: false, title: None, target: None, kind: None, status: Some("completed".into()), diffs: None,
    });
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].title.as_deref(), Some("ファイルを読む"));
    assert_eq!(tools[0].status.as_deref(), Some("completed"));
    assert_eq!(tools[0].target.as_deref(), Some("src/tui.rs"));
}

pub fn run_chat() -> Result<(), Box<dyn std::error::Error>> {
    let (diagnostics, log) = Diagnostics::open()?;
    let mut session = FxSession::connect(Some(log)).map_err(|err| {
        io::Error::other(format!("{err}（fx の診断ログ: {:?}）", diagnostics.path))
    })?;
    let abort = session.abort_handle();
    let initial_session = session.id().to_owned();
    let (requests, incoming) = mpsc::channel();
    let (outgoing, events) = mpsc::channel();

    // ACP の応答待ちで画面操作を止めないよう、通信は別スレッドに任せる。
    let worker = std::thread::spawn(move || {
        for request in incoming {
            let message = match request {
                ChatRequest::Prompt(message) => message,
                ChatRequest::ListSessions => {
                    let result = session.list_sessions().map_err(|err| err.to_string());
                    if outgoing.send(ChatEvent::Sessions(result)).is_err() {
                        break;
                    }
                    continue;
                }
                ChatRequest::SwitchSession(target) => {
                    let result = session.switch_session(target)
                        .map(|history| (session.id().to_owned(), history)).map_err(|err| err.to_string());
                    if outgoing.send(ChatEvent::Switched(result)).is_err() {
                        break;
                    }
                    continue;
                }
            };
            let mut filter = ReplyFilter::default();
            let emit = |event| outgoing.send(event).map_err(io::Error::other);
            let result = session.prompt(
                &message,
                |event| match event {
                    PromptEvent::Started(cancel) => emit(ChatEvent::Started(cancel)),
                    PromptEvent::Text(text) => filter.push(text, emit),
                    PromptEvent::Tool(tool) => {
                        if tool.starts_call && let Some(event) = std::mem::take(&mut filter).finish() {
                            emit(event)?;
                        }
                        emit(ChatEvent::Tool(tool))
                    }
                },
                |request| {
                    let (answer, response) = mpsc::channel();
                    if outgoing.send(ChatEvent::Permission(request.clone(), answer)).is_err() {
                        return Ok(None);
                    }
                    Ok(response.recv().unwrap_or(None))
                },
            );
            if let Some(event) = filter.finish() {
                if emit(event).is_err() {
                    break;
                }
            }
            let failed = result.is_err();
            if outgoing.send(ChatEvent::Done(result.map_err(|e| e.to_string()))).is_err() || failed {
                break;
            }
        }
        session
    });

    let result = run_screen(Vec::new(), Some(ChatConnection { requests, initial_session, events, diagnostics }));
    // 応答待ちで終了するときは、通信スレッドを待つ前に子プロセスを止める。
    let interrupted = !matches!(result, Ok(false));
    if interrupted {
        abort()?;
    }
    let closed = worker.join().map_err(|_| "fx 通信スレッドが異常終了しました")?.close();
    result?;
    if !interrupted {
        closed?;
    }
    Ok(())
}

fn run_screen(messages: Vec<Message>, chat: Option<ChatConnection>) -> io::Result<bool> {
    let mut terminal = ratatui::try_init()?;
    let live = chat.is_some();
    let result = (|| {
        execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
        if live {
            execute!(io::stdout(), SetCursorStyle::BlinkingBar)?;
        }
        screen_loop(&mut terminal, messages, chat)
    })();
    let cursor_reset = if live {
        execute!(io::stdout(), SetCursorStyle::DefaultUserShape)
    } else {
        Ok(())
    };
    let input_reset = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
    let restored = ratatui::try_restore();
    result.and_then(|busy| cursor_reset.and(input_reset).and(restored).map(|()| busy))
}

fn open_editor(
    terminal: &mut ratatui::DefaultTerminal,
    live: bool,
    path: &std::path::Path,
    line: u32,
    column: u32,
) -> io::Result<Option<String>> {
    // ファイル名は Ex コマンドに埋め込まず、作業ツリーのモデル行も無効にする。
    let mut command = std::process::Command::new("nvim");
    command.args(["--cmd", "set nomodeline noexrc", "-c", &format!("call cursor({line}, {column})"), "--"]).arg(path);
    let result = terminal_command(terminal, live, &mut command)?;
    Ok(command_error("Neovim", result))
}

fn terminal_command(
    terminal: &mut ratatui::DefaultTerminal,
    live: bool,
    command: &mut std::process::Command,
) -> io::Result<io::Result<std::process::ExitStatus>> {
    execute!(io::stdout(), SetCursorStyle::DefaultUserShape, DisableMouseCapture, DisableBracketedPaste)?;
    ratatui::try_restore()?;
    let result = command.status();
    *terminal = ratatui::try_init()?;
    execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    if live {
        execute!(io::stdout(), SetCursorStyle::BlinkingBar)?;
    }
    Ok(result)
}

fn command_error(label: &str, result: io::Result<std::process::ExitStatus>) -> Option<String> {
    match result {
        Ok(status) if status.success() => None,
        Ok(status) => Some(format!("{label}: {status}")),
        Err(err) => Some(format!("{label}: {err}")),
    }
}

#[derive(Default)]
struct QuitKeys(Option<Instant>);

impl QuitKeys {
    fn handle(&mut self, key: KeyEvent, now: Instant) -> Option<bool> {
        let ctrl_c = key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL;
        if key.kind != KeyEventKind::Press {
            return ctrl_c.then_some(false);
        }
        if ctrl_c {
            let previous = self.0.replace(now);
            Some(previous.is_some_and(|first| now.duration_since(first) <= Duration::from_secs(1)))
        } else {
            self.0 = None;
            None
        }
    }
}

#[test]
fn quit_requires_two_consecutive_ctrl_c_presses() {
    let mut keys = QuitKeys::default();
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let now = Instant::now();
    assert_eq!(keys.handle(ctrl_c, now), Some(false));
    let later = now + Duration::from_secs(2);
    assert_eq!(keys.handle(ctrl_c, later), Some(false));
    assert_eq!(keys.handle(KeyEvent::from(KeyCode::Esc), later), None);
    assert_eq!(keys.handle(ctrl_c, later), Some(false));
    let repeat = KeyEvent::new_with_kind(KeyCode::Char('c'), KeyModifiers::CONTROL, KeyEventKind::Repeat);
    assert_eq!(keys.handle(repeat, later), Some(false));
    assert_eq!(keys.handle(ctrl_c, later + Duration::from_millis(100)), Some(true));
}

fn cancel_key(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('x') && key.modifiers == KeyModifiers::CONTROL && key.kind == KeyEventKind::Press
}

fn confirm_permission(
    terminal: &mut ratatui::DefaultTerminal,
    request: &PermissionRequest,
    quit_keys: &mut QuitKeys,
) -> io::Result<ControlFlow<(), Option<usize>>> {
    let details = request.display();
    let mut top: usize = 0;
    let mut input = String::new();
    loop {
        terminal.draw(|frame| {
            let [body, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(2)])
                .areas(frame.area());
            let block = Block::bordered().title(" 権限確認 ");
            let inner = block.inner(body);
            let lines = wrap_lines(&details, usize::from(inner.width).max(1));
            let height = usize::from(inner.height);
            top = top.min(lines.len().saturating_sub(height));
            let visible: Vec<_> = lines.into_iter().skip(top).take(height).map(Line::raw).collect();
            frame.render_widget(Paragraph::new(visible).block(block), body);

            let choice = if input.is_empty() || request.choice(&input).is_some() { "" } else { "（無効な番号）" };
            frame.render_widget(
                Paragraph::new(format!("↑/↓: スクロール  番号 + Enter: 確定  Esc: ターン中止\n番号 > {input}{choice}")),
                footer,
            );
        })?;
        let Event::Key(key) = event::read()? else { continue };
        if let Some(quit) = quit_keys.handle(key, Instant::now()) {
            if quit {
                return Ok(ControlFlow::Break(()));
            }
            continue;
        }
        if cancel_key(key) {
            return Ok(ControlFlow::Continue(None));
        }
        if key.kind == KeyEventKind::Release || !key.modifiers.is_empty() {
            continue;
        }
        match key.code {
            KeyCode::Up => top = top.saturating_sub(1),
            KeyCode::Down => top = top.saturating_add(1),
            KeyCode::Esc => return Ok(ControlFlow::Continue(None)),
            KeyCode::Char(ch @ '0'..='9') if input.len() < 20 => input.push(ch),
            KeyCode::Backspace => { input.pop(); }
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                if let Some(index) = request.choice(&input) {
                    return Ok(ControlFlow::Continue(Some(index)));
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct BodyCursor {
    row: usize,
    col: usize,
}

struct Quote {
    message_id: usize,
    byte_range: Range<usize>,
}

struct Comment {
    quote: Quote,
    text: String,
}

fn focus_style(colorfgbg: Option<&str>, ghostty_config: Option<&str>, rex_light: Option<bool>) -> Style {
    let terminal_light = colorfgbg.and_then(|value| value.rsplit(';').next()?.trim().parse::<u8>().ok())
        .map(|background| matches!(background, 7 | 15 | 250..=255));
    let light = rex_light.or(terminal_light).or_else(|| {
        ghostty_config?.lines().filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            if !matches!(key.trim(), "theme" | "config-file") { return None; }
            let theme = value.trim().trim_matches('"');
            if theme.ends_with("-light") { Some(true) }
            else if theme.ends_with("-dark") { Some(false) }
            else { None }
        }).last()
    }).unwrap_or(false);
    Style::default().bg(if light { Color::Rgb(226, 238, 233) } else { Color::Rgb(30, 54, 50) })
}

#[cfg(target_os = "macos")]
fn rex_appearance_is_light(appearance: &str, system_dark: impl FnOnce() -> bool) -> Option<bool> {
    match appearance.trim().to_ascii_lowercase().as_str() {
        "light" => Some(true),
        "dark" => Some(false),
        "system" => Some(!system_dark()),
        _ => None,
    }
}

fn terminal_focus_style() -> Style {
    let colorfgbg = std::env::var("COLORFGBG").ok();
    let program = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let ghostty_config = (program.eq_ignore_ascii_case("ghostty")
        || std::env::var("TERM").is_ok_and(|name| name == "xterm-ghostty"))
        .then(|| {
            let root = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
            std::fs::read_to_string(root.join("ghostty/config")).ok()
        }).flatten();
    #[cfg(target_os = "macos")]
    let rex_light = program.eq_ignore_ascii_case("rex").then(|| {
        let appearance = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "com.superlogical.rex", "Workspace.appearance"]).output().ok()?;
        if !appearance.status.success() { return None; }
        rex_appearance_is_light(std::str::from_utf8(&appearance.stdout).ok()?, || {
            // macOS がライトの場合、AppleInterfaceStyle キー自体が存在しない。
            std::process::Command::new("/usr/bin/defaults").args(["read", "-g", "AppleInterfaceStyle"])
                .output().is_ok_and(|output| output.status.success() && output.stdout.trim_ascii().eq_ignore_ascii_case(b"dark"))
        })
    }).flatten();
    #[cfg(not(target_os = "macos"))]
    let rex_light = None;
    focus_style(colorfgbg.as_deref(), ghostty_config.as_deref(), rex_light)
}

#[test]
fn focus_style_keeps_light_and_dark_backgrounds_distinct() {
    let light = Style::default().bg(Color::Rgb(226, 238, 233));
    let dark = Style::default().bg(Color::Rgb(30, 54, 50));
    let ghostty_light = "config-file = ~/.config/ghostty/themes/hisoku-light";
    assert_eq!(focus_style(Some("0;15"), None, None), light);
    assert_eq!(focus_style(None, Some(ghostty_light), None), light);
    assert_eq!(focus_style(Some("15;0"), Some(ghostty_light), None), dark);
    assert_eq!(focus_style(None, None, None), dark);
    assert_eq!(focus_style(Some("0;15"), None, Some(false)), dark);
    assert_eq!(focus_style(None, None, Some(true)), light);
}

#[cfg(target_os = "macos")]
#[test]
fn rex_appearance_respects_explicit_modes_and_the_system_mode() {
    assert_eq!(rex_appearance_is_light("light\n", || true), Some(true));
    assert_eq!(rex_appearance_is_light("dark\n", || false), Some(false));
    assert_eq!(rex_appearance_is_light("system\n", || true), Some(false));
    assert_eq!(rex_appearance_is_light("system\n", || false), Some(true));
    assert_eq!(rex_appearance_is_light("unknown", || false), None);
}

const QUOTE_BG: Color = Color::Rgb(66, 101, 87);

fn pane_header(title: impl Into<Line<'static>>) -> Block<'static> {
    Block::default().title(title).title_style(Style::default().add_modifier(Modifier::BOLD))
}

fn tool_status<'a>(tools: &'a [ToolUpdate], turn_tools: &BTreeSet<String>, writing: bool) -> Option<std::borrow::Cow<'a, str>> {
    let mut current = tools.iter().rev().filter(|tool| turn_tools.contains(&tool.id));
    let mut active = current.clone().filter(|tool| matches!(tool.status.as_deref(), None | Some("pending" | "in_progress")));
    if let Some(tool) = active.next() {
        let label = tool_label(tool, false);
        let others = active.count();
        return Some(if others == 0 { label } else { format!("+{others} · {label}").into() });
    }
    // 開始と完了が同じ描画周期に届く短い操作でも、次の出力まで直前の操作を確認できるようにする。
    if writing { return None; }
    current.next().map(|tool| format!("last: {}", tool_label(tool, true)).into())
}

fn tool_label(tool: &ToolUpdate, finished: bool) -> std::borrow::Cow<'_, str> {
    let kind = match tool.kind.as_deref() {
        Some("execute") => "run",
        Some(kind) if kind != "other" => kind,
        _ => "tool",
    };
    let activity = match (kind, finished) {
        ("read", false) => "reading",
        ("search", false) => "searching",
        ("edit", false) => "editing",
        ("run", false) => "running",
        ("delete", false) => "deleting",
        ("move", false) => "moving",
        ("fetch", false) => "fetching",
        _ => kind,
    };
    if kind == "tool" && tool.target.is_none() {
        return tool.title.as_deref().unwrap_or(kind).into();
    }
    let target = tool.target.as_deref().or(tool.title.as_deref())
        .filter(|target| !target.eq_ignore_ascii_case(activity) && !target.eq_ignore_ascii_case(kind)
            && !tool.kind.as_deref().is_some_and(|name| target.eq_ignore_ascii_case(name)));
    match target {
        Some(target) => format!("{activity} ({target})").into(),
        None => activity.into(),
    }
}

fn chat_separator(status: &str, width: usize, elapsed: Option<Duration>) -> Line<'static> {
    let label: String = Span::raw(status).styled_graphemes(Style::default())
        .scan(width.saturating_sub(3 + (width / 4).clamp(1, 7)), |remaining, glyph| {
            let cells = Span::raw(glyph.symbol).width();
            *remaining = remaining.checked_sub(cells)?;
            Some(glyph.symbol)
        }).collect();
    let label = if label.is_empty() { String::new() } else { format!(" {label} ") };
    let rule = Style::default().fg(Color::White);
    let mut remaining = width;
    let mut spans = Vec::new();
    if !label.is_empty() {
        let label = Span::raw(label);
        remaining -= 1 + label.width();
        spans.extend([Span::styled("─", rule), label]);
    }
    if let Some(elapsed) = elapsed {
        let phase = (elapsed.as_millis() / 65 % 8) as usize;
        let lit = phase.min(8 - phase).min(remaining);
        spans.push(Span::styled("#".repeat(lit), rule));
        remaining -= lit;
    }
    spans.push(Span::styled("─".repeat(remaining), rule));
    Line::from(spans)
}

#[test]
fn chat_separator_lights_and_clears_four_marks_in_order() {
    assert_eq!(chat_separator("Ready", 18, None).to_string(), "─ Ready ──────────");
    for status in ["sessions", "commit plan", "review commit", "cancelling", "エラー"] {
        let line = chat_separator(status, 24, None);
        assert_eq!(line.width(), 24);
        assert_eq!(line.spans[0].style.fg, Some(Color::White));
        assert_eq!(line.spans[2].style.fg, Some(Color::White));
        assert_eq!(line.spans.len(), 3);
    }
    let line = |ms| chat_separator("read", 48, Some(Duration::from_millis(ms)));
    assert_eq!(line(64), line(0));
    for (phase, lit) in [0, 1, 2, 3, 4, 3, 2, 1, 0].into_iter().enumerate() {
        let frame = line(phase as u64 * 65);
        assert_eq!(frame.to_string(), format!("─ read {}{}", "#".repeat(lit), "─".repeat(41 - lit)));
        assert_eq!(frame.width(), 48);
        assert!(frame.spans.iter().skip(2).all(|span| span.style.fg == Some(Color::White)));
    }
    for width in 0..12 {
        assert_eq!(chat_separator("長い操作名", width, Some(Duration::from_millis(1170))).width(), width);
    }
}

#[test]
fn chat_shows_only_tools_that_are_active_in_the_current_turn() {
    let mut tools = Vec::new();
    for (id, kind, status) in [("stale", "edit", "in_progress"), ("one", "read", "in_progress"), ("two", "search", "pending")] {
        tools.push(ToolUpdate { id: id.into(), starts_call: true, title: None, target: None, kind: Some(kind.into()), status: Some(status.into()), diffs: None });
    }
    tools[1].title = Some("Read".into());
    tools[1].target = Some("src/tui.rs".into());
    tools[2].title = Some("symbol".into());
    let turn_tools = BTreeSet::from(["one".into(), "two".into()]);
    assert_eq!(tool_status(&tools, &turn_tools, false).as_deref(), Some("+1 · searching (symbol)"));
    tools[2].status = Some("completed".into());
    assert_eq!(tool_status(&tools, &turn_tools, true).as_deref(), Some("reading (src/tui.rs)"));
    tools[1].target = None;
    assert_eq!(tool_status(&tools, &turn_tools, false).as_deref(), Some("reading"));
    tools[1].status = Some("failed".into());
    assert_eq!(tool_status(&tools, &turn_tools, false).as_deref(), Some("last: search (symbol)"));
    assert_eq!(tool_status(&tools, &turn_tools, true), None);
    assert_eq!(tool_status(&tools, &BTreeSet::new(), false), None);
}

fn session_age(now: i64, updated_at: i64) -> String {
    let seconds = now.saturating_sub(updated_at).max(0);
    if seconds >= 86_400 {
        format!("{}d", seconds / 86_400)
    } else if seconds >= 3600 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}m", seconds / 60)
    }
}

#[test]
fn session_age_uses_minutes_hours_and_days() {
    assert_eq!(session_age(300, 0), "5m");
    assert_eq!(session_age(3599, 0), "59m");
    assert_eq!(session_age(3600, 0), "1h");
    assert_eq!(session_age(4 * 86_400, 0), "4d");
    assert_eq!(session_age(0, 5), "0m");
}

const SPLIT_MIN_WIDTH: u16 = 100;

fn pane_areas(area: Rect, workspace_only: bool) -> [Rect; 2] {
    if area.width >= SPLIT_MIN_WIDTH {
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(area)
    } else if workspace_only {
        [Rect::default(), area]
    } else {
        [area, Rect::default()]
    }
}

#[test]
fn narrow_layout_gives_the_visible_pane_the_full_width() {
    let narrow = Rect::new(0, 0, SPLIT_MIN_WIDTH - 1, 24);
    assert_eq!(pane_areas(narrow, false), [narrow, Rect::default()]);
    assert_eq!(pane_areas(narrow, true), [Rect::default(), narrow]);
    let wide = Rect::new(0, 0, SPLIT_MIN_WIDTH, 24);
    assert_eq!(pane_areas(wide, true).map(|pane| pane.width), [60, 40]);
}

fn workspace_panel(title: impl Into<Line<'static>>) -> Block<'static> {
    pane_header(title)
        .borders(Borders::LEFT)
        .border_style(Style::default().fg(Color::DarkGray))
        .padding(Padding::horizontal(1))
}

fn panel_lines(text: &str, width: usize) -> impl Iterator<Item = Line<'static>> {
    wrap_lines(text.trim_end_matches('\n'), width).into_iter().map(Line::raw)
}

fn append_section(lines: &mut Vec<Line<'static>>, width: usize, title: &str, body: &str) {
    if !lines.is_empty() {
        lines.push(Line::raw(""));
    }
    let heading = Style::default().add_modifier(Modifier::BOLD);
    lines.extend(panel_lines(title, width).map(|line| line.style(heading)));
    lines.extend(panel_lines(body, width));
}

#[test]
fn workspace_sections_keep_heading_and_gap_after_wrapping() {
    let mut lines = Vec::new();
    append_section(&mut lines, 4, "通知", "あいう");
    append_section(&mut lines, 4, "操作", "read");
    assert_eq!(lines.len(), 6);
    assert!(lines[0].style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(lines[2].spans[0].content, "う");
    assert_eq!(lines[3].width(), 0);
}

fn place_message<'a>(
    mut lines: Vec<Line<'a>>,
    role: &Role,
    area_width: u16,
    block_width: usize,
) -> Text<'a> {
    if area_width >= 3 {
        match role {
            Role::Agent => {
                for line in &mut lines {
                    line.spans.insert(0, Span::raw("┃ "));
                }
            }
            Role::User => {
                let padding = " ".repeat(usize::from(area_width).saturating_sub(block_width + 2));
                for line in &mut lines {
                    let free = block_width.saturating_sub(line.width());
                    line.spans.insert(0, Span::raw(padding.clone()));
                    line.spans.push(Span::raw(format!("{}┃", " ".repeat(free + 1))));
                }
                lines.push(Line::raw(format!("{padding}{}┛", "━".repeat(block_width + 1))));
            }
        }
    }

    Text::from(lines).alignment(Alignment::Left)
}

#[test]
fn chat_marks_the_speaker_on_the_outside_of_each_line() {
    let render = |role, width| place_message(vec![Line::raw("xy"), Line::raw("x")], role, width, 2).lines
        .into_iter().map(|line| line.to_string()).collect::<Vec<_>>();
    assert_eq!(render(&Role::Agent, 6), ["┃ xy", "┃ x"]);
    assert_eq!(render(&Role::User, 6), ["  xy ┃", "  x  ┃", "  ━━━┛"]);
    assert_eq!(render(&Role::Agent, 2), ["xy", "x"]);
    assert_eq!(text_width(&Role::Agent, 2), 2);
}

fn text_width(role: &Role, area_width: u16) -> usize {
    let width = usize::from(area_width);
    if width < 3 { return width.max(1); }
    let width = match role {
        Role::Agent => width,
        Role::User => (width * 2).div_ceil(3),
    };

    width.saturating_sub(2).max(1)
}

impl BodyCursor {
    fn clamp(&mut self, lines: &[String]) {
        self.row = self.row.min(lines.len() - 1);

        let columns = Span::raw(lines[self.row].as_str())
                .styled_graphemes(Style::default())
                .count();
        self.col = self.col.min(columns.saturating_sub(1));
    }

    fn move_by_key(&mut self, lines: &[String], key: char) {
        match key {
            'h' => self.col = self.col.saturating_sub(1),
            'l' => self.col += 1,
            'j' => self.row += 1,
            'k' => self.row = self.row.saturating_sub(1),
            _ => return,
        }

        self.clamp(lines);
    }
}

fn wrap_glyphs(text: &str, width: usize) -> Vec<Vec<Range<usize>>> {
    wrap_glyphs_by(text, width, |range| Span::raw(&text[range.clone()]).width())
        .into_iter().map(|(_, glyphs)| glyphs).collect()
}

fn wrap_glyphs_by(text: &str, width: usize, cells: impl Fn(&Range<usize>) -> usize) -> Vec<(usize, Vec<Range<usize>>)> {
    let mut lines = Vec::new();

    let mut source_start = 0;
    for source in text.split('\n') {
        let span = Span::raw(source);
        let mut line = Vec::new();
        let mut used = 0;
        let mut row_start = source_start;

        for grapheme in span.styled_graphemes(Style::default()) {
            let symbol = grapheme.symbol;
            let start = text.substr_range(symbol).unwrap().start;
            let range = start..start + symbol.len();
            let cells = cells(&range);

            if !line.is_empty() && cells > 0 && used + cells > width {
                lines.push((row_start, std::mem::take(&mut line)));
                row_start = start;
                used = 0;
            }

            line.push(range);
            used += cells;
        }

        lines.push((row_start, line));
        source_start += source.len() + 1;
    }

    lines
}

fn wrap_lines(text: &str, width: usize) -> Vec<String> {
    wrap_glyphs(text, width)
        .into_iter()
        .map(|line| line.into_iter().map(|range| &text[range]).collect())
        .collect()
}

#[derive(Default)]
struct HistoryLayout {
    width: u16,
    rows: Vec<Line<'static>>,
    messages: Vec<Range<usize>>,
}

impl HistoryLayout {
    fn invalidate_from(&mut self, index: usize) {
        if let Some(range) = self.messages.get(index) {
            self.rows.truncate(range.start);
            self.messages.truncate(index);
        }
    }

    fn update(&mut self, messages: &[Message], width: u16, comments: &[Comment], tool_markers: &BTreeMap<usize, Vec<usize>>) {
        if self.width != width {
            self.invalidate_from(0);
            self.width = width;
        }
        // 変更されていない発言は、入力やスクロールだけでは折り返し直さない。
        for entry in &messages[self.messages.len()..] {
            let start = self.rows.len();
            let lines = quote_lines(entry, text_width(&entry.role, width), comments, false, tool_markers.get(&entry.id).map_or(&[], Vec::as_slice));
            let block_width = lines.iter().map(Line::width).max().unwrap_or(0);
            for line in place_message(lines, &entry.role, width, block_width).lines {
                let mut spans: Vec<Span<'static>> = Vec::new();
                for span in line.spans {
                    if let Some(last) = spans.last_mut().filter(|last| last.style == span.style) {
                        last.content.to_mut().push_str(&span.content);
                    } else {
                        spans.push(Span::styled(span.content.into_owned(), span.style));
                    }
                }
                self.rows.push(Line::from(spans).style(line.style));
            }
            self.messages.push(start..self.rows.len());
            self.rows.push(Line::raw(""));
        }
    }

    fn rows(&self) -> &[Line<'static>] {
        &self.rows[..self.rows.len().saturating_sub(1)]
    }
}

#[test]
fn history_layout_reuses_rows_and_rebuilds_after_changes() {
    let mut messages = vec![
        Message { id: 0, role: Role::Agent, text: "**first**".into() },
        Message { id: 1, role: Role::Agent, text: "last".into() },
    ];
    let mut layout = HistoryLayout::default();
    layout.update(&messages, 20, &[], &BTreeMap::new());
    let first_span = layout.rows()[0].spans[1].content.as_ptr();
    layout.update(&messages, 20, &[], &BTreeMap::new());
    assert_eq!(layout.rows()[0].spans[1].content.as_ptr(), first_span);
    assert_eq!(layout.messages, [0..1, 2..3]);
    messages[1].text.push_str("\nmore");
    layout.invalidate_from(1);
    layout.update(&messages, 20, &[], &BTreeMap::new());
    assert_eq!(layout.rows()[0].spans[1].content.as_ptr(), first_span);
    assert_eq!(layout.rows()[3].to_string(), "┃ more");
    let comments = [Comment { quote: Quote { message_id: 0, byte_range: 2..7 }, text: "確認".into() }];
    layout.invalidate_from(0);
    layout.update(&messages, 20, &comments, &BTreeMap::new());
    assert_eq!(layout.rows()[0].to_string(), "┃ #1");
    layout.update(&messages, 3, &comments, &BTreeMap::new());
    assert!(layout.messages[0].len() > 2);
}

#[test]
fn composer_paste_inserts_multiline_text_at_cursor() {
    let mut composer = Composer { text: "前後".into(), cursor: "前".len(), ..Composer::default() };
    composer.paste("x\r\ny\t\u{1b}");
    assert_eq!(composer.text, "前x\ny    後");
    assert_eq!(composer.cursor, "前x\ny    ".len());
}

fn quote_lines<'a>(entry: &'a Message, width: usize, comments: &[Comment], show_source: bool, tool_markers: &[usize]) -> Vec<Line<'a>> {
    let mut ranges: Vec<_> = comments.iter().enumerate()
        .filter(|(_, comment)| comment.quote.message_id == entry.id)
        .map(|(index, comment)| (index + 1, &comment.quote.byte_range, false))
        .collect();
    let highlight = Style::default().bg(QUOTE_BG);
    let markup = match entry.role { Role::Agent => crate::markdown::markup(&entry.text), Role::User => crate::markdown::Markup::default() };
    let symbol = |range: &Range<usize>| if show_source { &entry.text[range.clone()] } else { markup.symbol(&entry.text, range) };
    let mut lines = Vec::new();

    for (row_start, glyphs) in wrap_glyphs_by(&entry.text, width, |range| Span::raw(symbol(range)).width()) {
        if !show_source && tool_markers.binary_search(&row_start).is_ok() {
            lines.push(Line::styled(&"..."[..width.min(3)], Style::default().add_modifier(Modifier::DIM)));
            continue;
        }
        let empty_row = glyphs.is_empty();
        let mut labels = Vec::new();
        let spans: Vec<_> = glyphs.into_iter().filter_map(|glyph| {
            let mut style = markup.style_at(glyph.start);
            for (number, range, seen) in &mut ranges {
                if glyph.start < range.end && range.start < glyph.end {
                    style = style.patch(highlight);
                    if !*seen {
                        labels.push(*number);
                        *seen = true;
                    }
                }
            }
            let text = symbol(&glyph);
            (!text.is_empty()).then(|| Span::styled(text, style))
        }).collect();

        if !labels.is_empty() {
            // 番号を別の行に置き、複数の引用が同じ行にあっても本文の折り返しを変えない。
            let label = labels.iter().map(|number| format!("#{number}")).collect::<Vec<_>>().join(" ");
            lines.extend(wrap_lines(&label, width).into_iter().map(Line::raw));
        }
        if empty_row || !spans.is_empty() {
            lines.push(Line::from(spans));
        }
    }
    lines
}

#[test]
fn markdown_history_hides_markers_but_details_keep_source() {
    let text = "## 見出し\n- **太字** と [リンク](https://example.org)\n- [x] 完了\n> 引用\n```rust\nlet n = 42;\n```";
    let entry = Message { id: 0, role: Role::Agent, text: text.into() };
    let render = |source| quote_lines(&entry, 80, &[], source, &[]).iter().map(Line::to_string).collect::<Vec<_>>();
    assert_eq!(render(false), ["見出し", "• 太字 と リンク", "☑ 完了", "│ 引用", "▸ rust", "let n = 42;"]);
    assert_eq!(render(true), text.lines().collect::<Vec<_>>());
    let narrow = quote_lines(&entry, 9, &[], false, &[]);
    assert!(narrow.iter().all(|line| line.width() <= 9));
}

#[test]
fn tool_marker_is_dim_and_only_in_the_history_view() {
    let entry = Message { id: 0, role: Role::Agent, text: "前\n\n後".into() };
    let marker = ["前\n".len()];
    let preview = quote_lines(&entry, 3, &[], false, &marker);
    assert_eq!(preview[1].to_string(), "...");
    assert!(preview[1].style.add_modifier.contains(Modifier::DIM));
    let mut layout = HistoryLayout::default();
    layout.update(std::slice::from_ref(&entry), 8, &[], &BTreeMap::from([(0, marker.to_vec())]));
    assert_eq!(layout.rows()[1].to_string(), "┃ ...");
    assert!(layout.rows()[1].style.add_modifier.contains(Modifier::DIM));
    assert_eq!(quote_lines(&entry, 3, &[], true, &marker)[1].to_string(), "");
    assert_eq!(entry.text, "前\n\n後");
}

#[test]
fn markdown_quote_keeps_original_bytes_after_wrapping() {
    let entry = Message { id: 1, role: Role::Agent, text: "**太字** `x`".into() };
    let comments = [Comment {
        quote: Quote { message_id: 1, byte_range: 2..8 },
        text: "選択".into(),
    }];
    for width in [4, 20] {
        let lines = quote_lines(&entry, width, &comments, false, &[]);
        let marked: String = lines.iter().flat_map(|line| &line.spans)
            .filter(|span| span.style.bg == Some(QUOTE_BG))
            .inspect(|span| assert!(span.style.add_modifier.contains(Modifier::BOLD)))
            .map(|span| span.content.as_ref()).collect();
        assert_eq!(marked, "太字");
    }
}

#[test]
fn multiple_comment_labels_follow_quotes_when_rewrapped() {
    let entry = Message { id: 7, role: Role::Agent, text: "あいうえ".into() };
    let comments = [
        Comment { quote: Quote { message_id: 7, byte_range: 3..9 }, text: "最初".into() },
        Comment { quote: Quote { message_id: 7, byte_range: 6..12 }, text: "次".into() },
        Comment { quote: Quote { message_id: 8, byte_range: 0..3 }, text: "別の発言".into() },
    ];
    let wide = quote_lines(&entry, 8, &comments, false, &[]);
    assert_eq!(wide[0].spans[0].content, "#1 #2");
    let narrow = quote_lines(&entry, 4, &comments, false, &[]);
    assert_eq!(narrow[0].spans[0].content, "#1");
    assert_eq!(narrow[2].spans[0].content, "#2");
    for lines in [&wide, &narrow] {
        let marked: String = lines.iter().flat_map(|line| &line.spans)
            .filter(|span| span.style.bg.is_some()).map(|span| span.content.as_ref()).collect();
        assert_eq!(marked, "いうえ");
    }
}

fn quote_text<'a>(messages: &'a [Message], quote: &Quote) -> Option<&'a str> {
    messages.iter().find(|entry| entry.id == quote.message_id)?.text.get(quote.byte_range.clone())
}

fn comment_prompt(messages: &[Message], comments: &[Comment]) -> Option<String> {
    if comments.is_empty() {
        return None;
    }
    let mut prompt = format!("以下の引用コメント（{}件）に順番に対応してください。引用は参照用です。\n", comments.len());
    for (index, comment) in comments.iter().enumerate() {
        let quote = quote_text(messages, &comment.quote)?;
        prompt.push_str(&format!("\n#{} 引用:\n", index + 1));
        for line in quote.split('\n') {
            prompt.push_str(&format!("> {line}\n"));
        }
        prompt.push_str(&format!("コメント: {}\n", comment.text));
    }
    Some(prompt)
}

#[test]
fn comment_prompt_includes_all_quotes_in_number_order() {
    let messages = [Message { id: 7, role: Role::Agent, text: "あい\nうえ".into() }];
    let mut comments = [
        Comment { quote: Quote { message_id: 7, byte_range: 3..10 }, text: "最初".into() },
        Comment { quote: Quote { message_id: 7, byte_range: 10..13 }, text: "次".into() },
    ];
    let prompt = comment_prompt(&messages, &comments).unwrap();
    assert!(prompt.ends_with("#1 引用:\n> い\n> う\nコメント: 最初\n\n#2 引用:\n> え\nコメント: 次\n"));
    assert!(comment_prompt(&messages, &[]).is_none());
    comments[1].quote.message_id = 8;
    assert!(comment_prompt(&messages, &comments).is_none());
}

fn selected_range(
    text: &str,
    width: usize,
    anchor: (usize, usize),
    cursor: (usize, usize),
) -> Option<Range<usize>> {
    let start = anchor.min(cursor);
    let end = anchor.max(cursor);
    let mut start_byte = None;
    let mut row = 0;
    let mut source_start = 0;

    for source in text.split('\n') {
        let mut chars = source
            .char_indices()
            .filter(|&(_, ch)| !ch.is_control())
            .peekable();

        for line in wrap_lines(source, width) {
            if line.is_empty() {
                let at = source_start + source.len();
                if (row, 0) == start {
                    start_byte = Some(at);
                }
                if (row, 0) ==end {
                    return Some(start_byte?..at);
                }
            }

            for (col, grapheme) in Span::raw(line.as_str())
                .styled_graphemes(Style::default())
                .enumerate()
            {
                let (first, _) = *chars.peek()?;
                let (last, ch) = chars.nth(grapheme.symbol.chars().count() - 1)?;

                if (row, col) == start {
                    start_byte = Some(source_start + first);
                }
                if (row, col) == end {
                    let end_byte = source_start + last + ch.len_utf8();
                    return Some(start_byte?..end_byte);
                }
            }

            row += 1;
        }

        source_start += source.len() + 1;
    }

    None
}

#[test]
fn quote_range_survives_rewrap() {
    let text = "あいう\nXYZ";

    let narrow = selected_range(text, 4, (2, 1), (0, 1)).unwrap();
    let wide = selected_range(text, 8, (0, 1), (1, 1)).unwrap();

    assert_eq!(narrow, wide);
    assert_eq!(&text[narrow], "いう\nXY");
}

fn demo_messages() -> Vec<Message> {
    vec![
        Message {
            id: 0,
            role: Role::User,
            text: "会話の表示を試したい。".into(),
        },
        Message {
            id: 1,
            role: Role::Agent,
            text: "まずは短い発言で、左右の配置を確認しましょう。".into(),
        },
        Message {
            id: 2,
            role: Role::User,
            text: "次は狭い端末でも試したいので、改行を入れない長い発言を用意してください。画面の右端でどこまで見えるのか、発言を開いたときに続きへ移動できるのか、端末の幅を変えるとどう見え方が変わるのかを確認したいです。".into(),
        },
        Message {
            id: 3,
            role: Role::Agent,
            text: "まず、この長い発言を選んで開いてみてください。\n\n短い行。\n次は少し長い行です。短い行と長い行を上下に移動すると、カーソルの列がどう変わるかを確認できます。\n最後の行には日本語と英語を混ぜます：東京 / Tokyo / １２３ / abc".into(),
        },
        Message {
            id: 4,
            role: Role::User,
            text: "コードが含まれる返答も見たい。\nRustの短い例を出して。".into(),
        },
        Message {
            id: 5,
            role: Role::Agent,
            text: r#"### Rust の例

次のコードは、**発言**を `println!` で順番に表示します。

```rust
let messages = ["こんにちは", "また明日"];
for (index, message) in messages.iter().enumerate() {
    println!("{index}: {message}");
}
```

- 空行を挟んだときの見え方
- コードの字下げが崩れないか
- 短い行から長い行に移動したときのカーソル位置"#.into(),
        },
        Message {
            id: 6,
            role: Role::User,
            text: "最後に、日本語と絵文字が混ざった行でカーソルを動かしたい。".into(),
        },
        Message {
            id: 7,
            role: Role::Agent,
            text: "日本語：こんにちは、世界。\n絵文字：猫🐈と犬🐕、開発者👩‍💻、旗🇯🇵。\n結合文字：cafe\u{301} と café は似て見えます。\n\n以上です。".into(),
        },
    ]
}

#[derive(Default)]
struct Composer {
    text: String,
    cursor: usize,
    preferred_column: Option<u16>,
    top: usize,
}

struct ComposerRow {
    text: Range<usize>,
    stops: Vec<(usize, u16)>,
}

impl Composer {
    fn rows(&self, width: u16) -> Vec<ComposerRow> {
        // 折り返し後も各カーソル位置を元の本文のバイト位置に対応させる。
        let available = usize::from(width.saturating_sub(3)).max(1);
        let mut rows = Vec::new();
        let mut offset = 0;
        for line in self.text.split('\n') {
            let glyph_rows = wrap_glyphs(line, available);
            let last_row = glyph_rows.len() - 1;
            for (index, glyphs) in glyph_rows.into_iter().enumerate() {
                let start = glyphs.first().map_or(0, |glyph| glyph.start);
                let mut end = start;
                let mut column = 0;
                let mut stops = Vec::new();
                for glyph in glyphs {
                    stops.push((offset + glyph.start, column));
                    column += Span::raw(&line[glyph.clone()]).width() as u16;
                    end = glyph.end;
                }
                // 自動折り返しの境界は次の行頭にだけ置く。
                if index == last_row {
                    stops.push((offset + end, column));
                }
                rows.push(ComposerRow { text: offset + start..offset + end, stops });
            }
            offset += line.len() + 1;
        }
        rows
    }

    fn position(&mut self, rows: &[ComposerRow]) -> (usize, u16) {
        // 結合文字の挿入などで境界が変わったときは、文字の末尾に進める。
        let mut row = rows.partition_point(|row| row.stops[0].0 <= self.cursor).saturating_sub(1);
        let mut stop = rows[row].stops.partition_point(|&(at, _)| at < self.cursor);
        if stop == rows[row].stops.len() {
            row += 1;
            stop = 0;
        }
        let (at, column) = rows[row].stops[stop];
        self.cursor = at;
        (row, column)
    }

    fn select_skill(&mut self, name: &str) -> bool {
        if name.is_empty() || name.len() > 64 || !name.chars().all(skill_name_char) {
            return false;
        }
        self.text.insert_str(0, &format!("${name} "));
        self.cursor += name.len() + 2;
        self.preferred_column = None;
        true
    }

    fn paste(&mut self, text: &str) {
        let text: String = text.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ")
            .chars().filter(|ch| *ch == '\n' || !ch.is_control()).collect();
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.preferred_column = None;
    }

    fn edit(&mut self, key: KeyEvent, width: u16) {
        let vertical = matches!(key.code, KeyCode::Up | KeyCode::Down) && key.modifiers.is_empty();
        if !vertical {
            self.preferred_column = None;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Enter, KeyModifiers::SHIFT) | (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                self.text.insert(self.cursor, '\n');
                self.cursor += 1;
            }
            (KeyCode::Char(ch), modifiers) if !ch.is_control()
                && !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.text.insert(self.cursor, ch);
                self.cursor += ch.len_utf8();
            }
            (KeyCode::Home, KeyModifiers::NONE) => {
                self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1);
            }
            (KeyCode::End, KeyModifiers::NONE) => {
                self.cursor += self.text[self.cursor..].find('\n').unwrap_or(self.text.len() - self.cursor);
            }
            (KeyCode::Up | KeyCode::Down, KeyModifiers::NONE) => {
                let rows = self.rows(width);
                let (row, column) = self.position(&rows);
                let preferred = *self.preferred_column.get_or_insert(column);
                let target = if key.code == KeyCode::Up { row.checked_sub(1) } else { Some(row + 1) };
                if let Some(target) = target.and_then(|row| rows.get(row)) {
                    self.cursor = target.stops.iter().take_while(|&&(_, col)| col <= preferred)
                        .last().unwrap_or(&target.stops[0]).0;
                }
            }
            (code @ (KeyCode::Left | KeyCode::Right | KeyCode::Backspace | KeyCode::Delete), KeyModifiers::NONE) => {
                let rows = self.rows(width);
                let mut stops = rows.iter().flat_map(|row| row.stops.iter().map(|&(at, _)| at));
                if matches!(code, KeyCode::Left | KeyCode::Backspace) {
                    if let Some(at) = stops.take_while(|&at| at < self.cursor).last() {
                        if code == KeyCode::Backspace {
                            self.text.drain(at..self.cursor);
                        }
                        self.cursor = at;
                    }
                } else if let Some(at) = stops.find(|&at| at > self.cursor) {
                    if code == KeyCode::Delete {
                        self.text.drain(self.cursor..at);
                    } else {
                        self.cursor = at;
                    }
                }
            }
            _ => {}
        }
    }
}

fn matching_skills<'a>(skills: &'a [workspace::SkillCandidate], query: &str) -> impl Iterator<Item = &'a workspace::SkillCandidate> {
    let query = query.to_ascii_lowercase();
    skills.iter().filter(move |skill| skill.name.to_ascii_lowercase().contains(&query))
}

#[test]
fn skill_selection_only_edits_the_draft() {
    let mut input = Composer { text: "本文".into(), cursor: "本".len(), ..Composer::default() };
    assert!(!input.select_skill("wrong name"));
    assert!(input.select_skill("review-tests"));
    assert_eq!(input.text, "$review-tests 本文");
    assert_eq!(input.cursor, "$review-tests 本".len());
}

#[test]
fn composer_wraps_and_moves_by_display_row_and_grapheme() {
    let mut input = Composer { text: "あいx\n\n👩‍💻y".into(), ..Composer::default() };
    let rows = input.rows(7);
    assert_eq!(rows.iter().map(|row| &input.text[row.text.clone()]).collect::<Vec<_>>(), ["あい", "x", "", "👩‍💻y"]);
    input.cursor = "あ".len();
    assert_eq!(input.position(&rows), (0, 2));
    for _ in 0..3 {
        input.edit(KeyCode::Down.into(), 7);
    }
    assert_eq!(input.position(&rows), (3, 2));
    input.edit(KeyCode::Backspace.into(), 7);
    assert_eq!(input.text, "あいx\n\ny");
    input.edit(KeyCode::Left.into(), 7);
    input.edit(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL), 7);
    input.edit(KeyCode::Char('z').into(), 7);
    assert_eq!(input.text, "あいx\n\nz\ny");
}

enum CommitState {
    Planning,
    Review(String),
    Cancelling,
    Applying,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Workspace {
    Home,
    Comments,
    Activity,
    Sessions,
    Skills,
    Note,
    Git,
    AgentDiff,
}

fn screen_loop(
    terminal: &mut ratatui::DefaultTerminal,
    mut message: Vec<Message>,
    mut chat: Option<ChatConnection>,
) -> io::Result<bool> {
    let focus_style = terminal_focus_style();
    let mut workspace_view = Workspace::Home;
    let mut workspace_only = false;
    let mut compact = false;
    let mut home_top: usize = 0;
    let mut skill_name = String::new();
    let mut skill_diagnostics: Option<String> = None;
    let mut skills = Vec::new();
    let mut skill_selected: usize = 0;
    let mut extra_top = 0usize;
    let mut git_text = String::new();
    let mut push_pending = false;
    let mut commit_job: Option<crate::fcom::Job> = None;
    let mut commit_state = CommitState::Planning;
    let mut commit_enter_at: Option<Instant> = None;
    let mut git_result = None;
    let mut editor_error: Option<String> = None;
    let mut current_session = chat.as_ref().map(|chat| chat.initial_session.clone()).unwrap_or_default();
    let mut sessions = Vec::<SessionInfo>::new();
    let mut session_index: usize = 0;
    let mut session_error = None;
    let mut confirm_switch = false;
    let mut activity_top: usize = 0;
    let mut tools = Vec::new();
    let mut notices = VecDeque::new();
    let mut quit_keys = QuitKeys::default();
    let mut input = Composer::default();
    let mut composer_width = 0;
    let mut composing = chat.is_some();
    let mut busy = false;
    let mut reply_index = None;
    let mut after_tool = false;
    let mut tool_markers = BTreeMap::<usize, Vec<usize>>::new();
    let mut turn_active = false;
    let mut prompt_cancel = None::<PromptCancel>;
    let mut cancelling = false;
    let mut cancelled = false;
    let mut writing = false;
    let separator_clock = Instant::now();
    let mut turn_tools = BTreeSet::new();
    let mut turn_message = 0;
    let mut pending_diffs: BTreeMap<String, (bool, String)> = BTreeMap::new();
    let mut turn_diffs: BTreeMap<usize, String> = BTreeMap::new();
    let mut follow_tail = true;
    let mut selected = 0;
    let mut top_row = 0;
    let mut reveal_selection = false;

    let mut opened: Option<usize> = None;

    let mut cursor = BodyCursor::default();

    let mut selection_anchor: Option<(usize, usize)> = None;

    let mut quote_preview: Option<Quote> = None;

    let mut comments: Vec<Comment> = Vec::new();
    let mut comments_top: usize = 0;
    let mut send_preview: Option<String> = None;
    let mut draft: Option<String> = None;

    let mut viewport_width = 0;
    let mut history_layout = HistoryLayout::default();
    let mut history_area = Rect::default();
    let mut right_area = Rect::default();
    let mut detail_top: Option<usize> = None;
    let mut detail_first_row = 0;
    let mut pending_event = None;

    loop {
        if let Some(chat) = &chat {
            while busy {
                match chat.events.try_recv() {
                    Ok(ChatEvent::Text(text)) if !text.is_empty() => {
                        writing = true;
                        let index = *reply_index.get_or_insert_with(|| {
                            let id = message.len();
                            message.push(Message { id, role: Role::Agent, text: String::new() });
                            if follow_tail {
                                selected = id;
                            }
                            id
                        });
                        if let Some(at) = crate::fx::append_reply(&mut message[index].text, &text, &mut after_tool) {
                            tool_markers.entry(message[index].id).or_default().push(at);
                        }
                        history_layout.invalidate_from(index);
                    }
                    Ok(ChatEvent::Text(_)) => {}
                    Ok(ChatEvent::Tool(mut tool)) => {
                        after_tool |= tool.starts_call;
                        if tool.starts_call {
                            writing = false;
                        }
                        turn_tools.insert(tool.id.clone());
                        let id = tool.id.clone();
                        let diffs = tool.diffs.take();
                        record_tool(&mut tools, tool);
                        let completed = tools.iter().find(|tool| tool.id == id)
                            .is_some_and(|tool| tool.status.as_deref() == Some("completed"));
                        if let Some(diffs) = diffs {
                            if diffs.is_empty() {
                                pending_diffs.remove(&id);
                            } else if pending_diffs.len() < 20 || pending_diffs.contains_key(&id) {
                                let mut text = diffs.iter().take(8).map(workspace::diff_excerpt).collect::<Vec<_>>().join("\n");
                                if diffs.len() > 8 { text.push_str("\n… 残りのファイルは省略\n"); }
                                pending_diffs.insert(id, (completed, text));
                            }
                        } else if let Some((status, _)) = pending_diffs.get_mut(&id) {
                            *status = completed;
                        }
                    }
                    Ok(ChatEvent::Notice(notice)) => {
                        if notices.len() == 20 {
                            notices.pop_front();
                        }
                        notices.push_back(notice);
                    }
                    Ok(ChatEvent::Started(cancel)) => {
                        if cancelling {
                            cancel.send()?;
                        } else {
                            prompt_cancel = Some(cancel);
                        }
                    }
                    Ok(ChatEvent::Permission(request, answer)) => {
                        let choice = if cancelling {
                            None
                        } else {
                            let ControlFlow::Continue(choice) = confirm_permission(terminal, &request, &mut quit_keys)? else {
                                return Ok(busy);
                            };
                            choice
                        };
                        cancelling |= choice.is_none();
                        answer.send(choice).map_err(io::Error::other)?;
                    }
                    Ok(ChatEvent::Sessions(result)) => {
                        busy = false;
                        match result {
                            Ok(entries) => sessions = entries,
                            Err(err) => session_error = Some(terminal_text(&err)),
                        }
                    }
                    Ok(ChatEvent::Switched(result)) => {
                        busy = false;
                        match result {
                            Ok((id, history)) => {
                                current_session = id;
                                tool_markers.clear();
                                message = history.into_iter().enumerate().map(|(id, item)| {
                                    let (role, text) = match item {
                                        HistoryMessage::User(text) => (Role::User, text),
                                        HistoryMessage::Agent(text, markers) => {
                                            if !markers.is_empty() {
                                                tool_markers.insert(id, markers);
                                            }
                                            (Role::Agent, text)
                                        }
                                    };
                                    Message { id, role, text }
                                }).collect();
                                selected = message.len().saturating_sub(1);
                                top_row = 0;
                                follow_tail = true;
                                reveal_selection = false;
                                opened = None;
                                selection_anchor = None;
                                quote_preview = None;
                                comments.clear();
                                history_layout.invalidate_from(0);
                                detail_top = None;
                                comments_top = 0;
                                tools.clear();
                                pending_diffs.clear();
                                turn_diffs.clear();
                                draft = None;
                                input = Composer::default();
                                composing = true;
                                cancelled = false;
                                workspace_only = false;
                                workspace_view = Workspace::Home;
                            }
                            Err(err) => session_error = Some(terminal_text(&err)),
                        }
                    }
                    Ok(ChatEvent::Done(result)) => {
                        busy = false;
                        turn_active = false;
                        prompt_cancel = None;
                        cancelling = false;
                        writing = false;
                        turn_tools.clear();
                        let diff = std::mem::take(&mut pending_diffs).into_values()
                            .filter_map(|(completed, text)| completed.then_some(text))
                            .collect::<Vec<_>>().join("\n");
                        turn_diffs.insert(turn_message, diff);
                        if turn_diffs.len() > 10 { turn_diffs.pop_first(); }
                        reply_index = None;
                        after_tool = false;
                        cancelled = result.map_err(io::Error::other)?;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(err) => return Err(io::Error::other(err)),
                }
            }
        }

        if let Some(job) = &commit_job {
            let result = match job.events.try_recv() {
                Ok(crate::fcom::Event::Plan(text)) => {
                    if matches!(commit_state, CommitState::Planning) {
                        commit_state = CommitState::Review(text);
                        extra_top = 0;
                    }
                    None
                }
                Ok(crate::fcom::Event::Done(result)) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(io::Error::other("fcom の接続が切れました"))),
            };
            if let Some(result) = result {
                git_result = Some(result.map(str::to_owned).unwrap_or_else(|err| format!("fcom: {err}")));
                git_text = workspace::git_status().unwrap_or_else(|err| format!("Git: {err}"));
                commit_job = None;
                extra_top = 0;
            }
        }
        let mut commit_plan_visible = false;

        let diagnostics = if workspace_view == Workspace::Activity {
            chat.as_mut().map(|chat| {
                let text = chat.diagnostics.recent().unwrap_or_else(|err| format!("診断ログを読めません: {err}"));
                (chat.diagnostics.path.clone(), text)
            })
        } else {
            None
        };
        let note = (workspace_view == Workspace::Note).then(workspace::read_note);
        terminal.draw(|frame| {
            compact = frame.area().width < SPLIT_MIN_WIDTH;
            if !compact { workspace_only = false; }
            let needs_workspace = send_preview.is_some() || draft.is_some() || push_pending
                || commit_job.is_some() || matches!(workspace_view, Workspace::Skills | Workspace::Sessions);
            let [area, workspace] = pane_areas(frame.area(), workspace_only || needs_workspace);

            let area = area.inner(Margin::new(1, 0));
            let area = if !area.is_empty() && chat.is_some() {
                composer_width = area.width;
                let rows = input.rows(composer_width);
                let (row, column) = input.position(&rows);
                let height = rows.len().min(usize::from((area.height / 2).clamp(1, 6)));
                input.top = input.top.min(rows.len() - height).min(row).max((row + 1).saturating_sub(height));
                let [history, composer] = Layout::vertical([
                    Constraint::Min(0),
                    Constraint::Length(height as u16),
                ])
                .areas(area);
                let preview: Vec<_> = rows.iter().skip(input.top).take(height).enumerate().map(|(index, row)| {
                    let prompt = Span::raw(if index == 0 { "› " } else { "  " });
                    let body = if input.text.is_empty() {
                        Span::styled("メッセージを入力", Style::default().add_modifier(Modifier::DIM))
                    } else {
                        Span::raw(&input.text[row.text.clone()])
                    };
                    Line::from(vec![prompt, body])
                }).collect();
                let style = if composing {
                    focus_style
                } else {
                    Style::default()
                };
                frame.render_widget(Paragraph::new(preview).style(style), composer);
                if composing && send_preview.is_none() && workspace_view != Workspace::Sessions
                    && row - input.top < usize::from(composer.height) && composer.width > 0
                {
                    frame.set_cursor_position((composer.x + (column + 2).min(composer.width - 1), composer.y + (row - input.top) as u16));
                }
                history
            } else {
                area
            };

            let [area, status_area] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
            let status: std::borrow::Cow<'_, str> = if let Some(err) = &editor_error {
                terminal_text(err).into()
            } else if cancelling {
                "cancelling".into()
            } else if turn_active {
                tool_status(&tools, &turn_tools, writing).unwrap_or_else(|| if writing { "writing".into() } else { "thinking".into() })
            } else if busy {
                "sessions".into()
            } else if commit_job.is_some() {
                match commit_state {
                    CommitState::Planning => "commit plan",
                    CommitState::Review(_) => "review commit",
                    CommitState::Cancelling => "cancelling",
                    CommitState::Applying => "committing",
                }.into()
            } else if cancelled {
                "Cancelled".into()
            } else {
                "Ready".into()
            };
            let animation = (turn_active && !cancelling && editor_error.is_none()).then(|| separator_clock.elapsed());
            if !status_area.is_empty() {
                frame.render_widget(chat_separator(&status, usize::from(status_area.width), animation), status_area);
            }

            let workspace = if !workspace.is_empty() && send_preview.is_none() {
                let keys = if compact && chat.is_some() {
                    "会話へ（Esc） コメント（p） ログ（a） セッション（s）\nスキル（$） Note（n） Git（t） 差分（d）"
                } else if compact {
                    "会話へ（Esc） コメント（p）\nNote（n） Git（t）"
                } else if chat.is_some() { "ホーム（w） コメント（p） ログ（a） セッション（s）\nスキル（$） Note（n） Git（t） 差分（d）" } else { "ホーム（w） コメント（p）\nNote（n） Git（t）" };
                let lines: Vec<_> = panel_lines(keys, usize::from(workspace.width).max(1)).collect();
                let [bar, body] = Layout::vertical([
                    Constraint::Length(lines.len() as u16), Constraint::Min(0),
                ]).areas(workspace);
                frame.render_widget(Paragraph::new(lines).style(focus_style), bar);
                body
            } else {
                workspace
            };

            history_area = area;
            right_area = workspace;
            if workspace.is_empty() {
                // 非表示のペインは描画せず、次に開いたときのスクロール位置を保つ。
            } else if workspace_view == Workspace::Home {
                let block = workspace_panel("ホーム");
                let inner = block.inner(workspace);
                let width = usize::from(inner.width).max(1);
                let mut lines = Vec::new();
                if chat.is_some() {
                    append_section(&mut lines, width, "会話", "入力（i） / 会話へ（Esc）\n送信（Enter）");
                }
                append_section(&mut lines, width, "コメント", "発言選択（j/k） / 開く（Enter）\n移動（hjkl） / 選択（v）\n引用（Enter） / コメント（c）");
                if chat.is_some() {
                    append_section(&mut lines, width, "作業スペース", "ログ（a） / 一括送信（b）\nセッション（s） / スキル（$）");
                }
                append_section(&mut lines, width, "共通", "スクロール（PgUp/PgDn）\n終了（Ctrl+C ×2）");
                append_section(&mut lines, width, "作業ツール", "Note（n） / Git（t）\n差分（d） / コードを開く（g）");
                append_section(&mut lines, width, "予定", "分岐 / prop-review");
                let height = usize::from(inner.height);
                home_top = home_top.min(lines.len().saturating_sub(height));
                let visible: Vec<_> = lines.into_iter().skip(home_top).take(height).collect();
                frame.render_widget(Paragraph::new(visible).block(block), workspace);
            } else if matches!(workspace_view, Workspace::Note | Workspace::Git | Workspace::AgentDiff) {
                let (title, text) = match &note {
                    Some(Ok(note)) if note.is_empty() => ("Note（e: 編集）", format!("{NOTE_PATH}\n\nまだメモはありません。")),
                    Some(Ok(note)) => ("Note（e: 編集）", note.clone()),
                    Some(Err(err)) => ("Note（e: 編集）", format!("{NOTE_PATH}: {err}")),
                    None if workspace_view == Workspace::AgentDiff => {
                        let selected_turn = message.get(..=selected).and_then(|items| items.iter().rev().find(|entry| matches!(entry.role, Role::User)));
                        let text = selected_turn.and_then(|entry| turn_diffs.get(&entry.id)).map(String::as_str);
                        let text = match text {
                            Some("") => "このターンで完了したツールから差分通知はありません。",
                            Some(diff) => diff,
                            None => "このターンの差分は保持されていません。",
                        };
                        ("agent-diff（発言選択: j/k）", text.to_owned())
                    }
                    None => {
                        let text = if commit_job.is_some() {
                            match &commit_state {
                                CommitState::Planning => "コミット計画を生成中…（Esc: 取消）".to_owned(),
                                CommitState::Review(text) => text.clone(),
                                CommitState::Cancelling => "取消を処理中…（コミットは実行しません）".to_owned(),
                                CommitState::Applying => "承認した計画を実行中…".to_owned(),
                            }
                        } else if push_pending {
                            format!("git push を実行しますか？\nEnter: 実行 / Esc: 取消\n\n{git_text}")
                        } else if let Some(result) = &git_result {
                            format!("{result}\n\n{git_text}")
                        } else {
                            git_text.clone()
                        };
                        ("Git（m: fcom / u: push）", text)
                    },
                };
                let reviewing_commit = commit_job.is_some() && matches!(commit_state, CommitState::Review(_));
                let block = workspace_panel(title);
                let block = if reviewing_commit { block.title_bottom(" Enter: 承認 / Esc: 取消 ") } else { block };
                let inner = block.inner(workspace);
                let height = usize::from(inner.height);
                commit_plan_visible = reviewing_commit && height > 0 && inner.width > 0;
                let lines: Vec<_> = panel_lines(&text, usize::from(inner.width).max(1)).collect();
                extra_top = extra_top.min(lines.len().saturating_sub(height));
                let visible: Vec<_> = lines.into_iter().skip(extra_top).take(height).collect();
                frame.render_widget(Paragraph::new(visible).block(block), workspace);
            } else if workspace_view == Workspace::Skills {
                let block = workspace_panel("スキル候補（Tab: 追加 / ?: 診断 / Esc: 戻る）");
                let inner = block.inner(workspace);
                let width = usize::from(inner.width).max(1);
                let height = usize::from(inner.height);
                let mut lines = Vec::new();
                if let Some(diagnostics) = &skill_diagnostics {
                    append_section(&mut lines, width, "fx の読み込み診断", diagnostics);
                    let top = extra_top.min(lines.len().saturating_sub(height));
                    lines = lines.into_iter().skip(top).take(height).collect();
                    extra_top = top;
                } else {
                    lines.push(Line::raw(format!("検索: {skill_name}▏")));
                    let matches: Vec<_> = matching_skills(&skills, &skill_name).collect();
                    skill_selected = skill_selected.min(matches.len().saturating_sub(1));
                    if matches.is_empty() {
                        lines.push(Line::raw(if skill_name.is_empty() { "候補なし · 名前を入力" } else { "候補なし · Tab で手動指定" }));
                    }
                    let visible = height.saturating_sub(1);
                    let top = skill_selected.saturating_sub(visible.saturating_sub(1));
                    for (index, skill) in matches.into_iter().enumerate().skip(top).take(visible) {
                        let source = if skill.ambiguous { format!("同名 · {}", skill.source) } else { skill.source.clone() };
                        let label = format!("${}  {source}  {}", skill.name, skill.description);
                        let style = if index == skill_selected { focus_style } else { Style::default() };
                        lines.push(Line::raw(label).style(style));
                    }
                }
                frame.render_widget(Paragraph::new(lines).block(block), workspace);
            } else if workspace_view == Workspace::Sessions {
                let status = if busy {
                    "セッション · 読み込み中".to_owned()
                } else if confirm_switch {
                    "入力・コメントを破棄（Enter）".to_owned()
                } else {
                    "セッション（↑↓ / Enter / Esc）".to_owned()
                };
                let block = workspace_panel(status);
                let inner = block.inner(workspace);
                let height = usize::from(inner.height);
                let mut lines = vec![Line::raw("新規会話")];
                let now = SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|time| time.as_secs() as i64);
                lines.extend(sessions.iter().map(|session| {
                    let active = if session.id == current_session { "● " } else { "  " };
                    let age = now.zip(session.updated_at).map(|(now, updated)| session_age(now, updated));
                    Line::raw(match age {
                        Some(age) => format!("{active}{age}  {}", session.title),
                        None => format!("{active}{}", session.title),
                    })
                }));
                if let Some(error) = &session_error {
                    lines.extend(panel_lines(error, usize::from(inner.width).max(1)));
                }
                if let Some(line) = lines.get_mut(session_index) {
                    line.style = focus_style;
                }
                let top = session_index.saturating_sub(height.saturating_sub(1));
                let visible: Vec<_> = lines.into_iter().skip(top).take(height).collect();
                frame.render_widget(Paragraph::new(visible).block(block), workspace);
            } else if let Some((log, diagnostics)) = &diagnostics {
                let block = workspace_panel("アクティビティ");
                let inner = block.inner(workspace);
                let width = usize::from(inner.width).max(1);
                let mut lines = Vec::new();
                if !notices.is_empty() {
                    let notices = notices.iter().rev().map(String::as_str).collect::<Vec<_>>().join("\n\n");
                    append_section(&mut lines, width, "fx の通知", &notices);
                }
                let mut content = String::new();
                for tool in tools.iter().rev() {
                    let kind = match tool.kind.as_deref() {
                        Some("execute") => "run",
                        Some(kind) => kind,
                        None => "tool",
                    };
                    let status = match tool.status.as_deref() {
                        Some("pending") => "待機",
                        Some("in_progress") => "実行中",
                        Some("completed") => "完了",
                        Some("failed") => "失敗",
                        Some(status) => status,
                        None => "状態不明",
                    };
                    let title = tool_label(tool, true);
                    content.push_str(&format!("[{kind}] {status} · {title}\n"));
                }
                if tools.is_empty() {
                    content.push_str("ツール通知なし\n");
                }
                append_section(&mut lines, width, "ツール操作", &content);
                let diagnostic_text = if diagnostics.is_empty() { "このセッションの診断なし" } else { diagnostics };
                append_section(&mut lines, width, "診断ログ · 最新 16 KiB", &format!("{log:?}\n\n{diagnostic_text}"));
                let height = usize::from(inner.height);
                activity_top = activity_top.min(lines.len().saturating_sub(height));
                let visible: Vec<_> = lines.into_iter().skip(activity_top).take(height).collect();
                frame.render_widget(Paragraph::new(visible).block(block), workspace);
            } else {
                let title = if send_preview.is_some() {
                    "送信内容の確認".to_owned()
                } else if chat.is_some() && !busy && draft.is_none() && !comments.is_empty() {
                    format!("コメント {}件 · b: 一括送信", comments.len())
                } else {
                    format!("コメント {}件", comments.len())
                };
                let mut block = workspace_panel(title);
                if send_preview.is_some() {
                    block = block.title_bottom(" Enter: 送信 / Esc: 取消 ");
                }
                let inner = block.inner(workspace);
                let width = usize::from(inner.width).max(1);
                let mut lines = Vec::new();
                if let Some(prompt) = &send_preview {
                    lines.extend(panel_lines(prompt, width));
                } else {
                    if let Some(quote) = quote_preview.as_ref().and_then(|quote| quote_text(&message, quote)) {
                        if let Some(text) = &draft {
                            append_section(&mut lines, width, "コメント入力", &format!("› {text}▏\n\n{quote}"));
                        } else {
                            append_section(&mut lines, width, "引用プレビュー · c: コメント", quote);
                        }
                    }
                    for (index, comment) in comments.iter().enumerate().rev() {
                        let quote = quote_text(&message, &comment.quote).unwrap_or("（引用を表示できません）");
                        append_section(&mut lines, width, &format!("#{} コメント", index + 1), &format!("{}\n\n引用: {quote}", comment.text));
                    }
                    if lines.is_empty() {
                        lines.extend(panel_lines("コメントはまだありません。", width)
                            .map(|line| line.style(Style::default().add_modifier(Modifier::DIM))));
                    }
                }
                let height = usize::from(inner.height);
                comments_top = comments_top.min(lines.len().saturating_sub(height));
                let visible: Vec<_> = lines.into_iter().skip(comments_top).take(height).collect();
                frame.render_widget(Paragraph::new(visible).block(block), workspace);
            }

            if area.is_empty() { return; }
            if viewport_width != area.width {
                selection_anchor = None;
                detail_top = None;
            }
            viewport_width = area.width;
            
            if let Some(index) = opened {
                let entry = &message[index];
                
                let wrapped = wrap_lines(&entry.text, text_width(&entry.role, area.width)); 
                cursor.clamp(&wrapped);

                let bordered = matches!(entry.role, Role::User) && area.width >= 3;
                let visible_rows = usize::from(area.height.saturating_sub(u16::from(bordered && area.height >= 2)));
                let max_top = wrapped.len().saturating_sub(visible_rows);
                let first_row = if let Some(top) = &mut detail_top {
                    *top = (*top).min(max_top);
                    *top
                } else {
                    cursor.row.saturating_sub(visible_rows.saturating_sub(1))
                };
                detail_first_row = first_row;
                let highlight = Style::default().add_modifier(Modifier::REVERSED);

                let current = (cursor.row, cursor.col);
                let anchor = selection_anchor.unwrap_or(current);
                let range = anchor.min(current)..=anchor.max(current);

                let lines = quote_lines(entry, text_width(&entry.role, area.width), &[], true, &[]);
                let block_width = lines.iter().map(Line::width).max().unwrap_or(0);
                let lines = lines.into_iter().enumerate().skip(first_row).take(visible_rows)
                    .map(|(row, mut line)| {
                        if !composing && (range.start().0..=range.end().0).contains(&row) {
                            if line.spans.is_empty() {
                                line.spans.push(Span::styled(".", highlight));
                            }
                            for (col, span) in line.spans.iter_mut().enumerate() {
                                if range.contains(&(row, col)) {
                                    span.style = span.style.patch(highlight);
                                }
                            }
                        }
                        line
                    }).collect();

                let mut text = place_message(lines, &entry.role, area.width, block_width);
                if bordered && first_row + visible_rows < wrapped.len() {
                    text.lines.pop();
                }
                let body = Paragraph::new(text);
                
                frame.render_widget(body, area);
                return;
            }
            
            let height = usize::from(area.height);
            history_layout.update(&message, area.width, &comments, &tool_markers);
            let rows = history_layout.rows();
            let selection = history_layout.messages.get(selected).cloned().unwrap_or(0..0);
            let (selected_start, selected_end) = (selection.start, selection.end);

            if reveal_selection && height > 0 {
                let end = selected_end.min(selected_start + height);
                top_row = top_row.clamp(end.saturating_sub(height), selected_start);
                reveal_selection = false;
            }

            let last_top = rows.len().saturating_sub(height);
            top_row = if chat.is_some() && follow_tail {
                last_top
            } else {
                top_row.min(last_top)
            };
            let visible = rows[top_row..rows.len().min(top_row + height)].to_vec();

            let list = Paragraph::new(visible);
            let start = selected_start.max(top_row);
            let end = selected_end.min(top_row + height);

            if !composing && start < end {
                let highlight_area = Rect::new(
                    area.x,
                    area.y + (start - top_row) as u16,
                    area.width,
                    (end - start) as u16,
                );

                frame.buffer_mut().set_style(
                    highlight_area,
                    focus_style,
                );
            }
            frame.render_widget(list, area);
        })?;
        
        let timeout = if busy || commit_job.is_some() {
            Some(Duration::from_millis(30))
        } else if matches!(workspace_view, Workspace::Activity | Workspace::Note) {
            Some(Duration::from_millis(250))
        } else {
            None
        };
        let deadline = timeout.map(|delay| Instant::now() + delay);
        let next = loop {
            if let Some(next) = pending_event.take() { break Some(next); }
            if let Some(deadline) = deadline {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else { break None; };
                if !event::poll(remaining)? { break None; }
            }
            let next = event::read()?;
            if !matches!(&next, Event::Mouse(mouse) if !matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)) {
                break Some(next);
            }
        };
        let key = match next {
            Some(Event::Key(key)) => key,
            Some(Event::Paste(text)) if workspace_view == Workspace::Skills && skill_diagnostics.is_none() => {
                let name = text.trim().trim_start_matches('$');
                if !name.is_empty() && name.chars().all(skill_name_char) && skill_name.len() + name.len() <= 64 {
                    skill_name.push_str(name);
                    skill_selected = 0;
                }
                continue;
            }
            Some(Event::Paste(text)) if draft.is_some() => {
                if let Some(draft) = &mut draft {
                    draft.extend(text.chars().map(|ch| if matches!(ch, '\n' | '\t') { ' ' } else { ch })
                        .filter(|ch| !ch.is_control()));
                }
                continue;
            }
            Some(Event::Paste(text)) if composing && send_preview.is_none() && draft.is_none()
                && workspace_view != Workspace::Sessions =>
            {
                input.paste(&text);
                continue;
            }
            Some(Event::Mouse(mouse)) => {
                let pane = |mouse: crossterm::event::MouseEvent| {
                    let point = (mouse.column, mouse.row).into();
                    if history_area.contains(point) { 1 } else if right_area.contains(point) { 2 } else { 0 }
                };
                let target = pane(mouse);
                let mut count = 1usize;
                // 同じ方向の連続イベントをまとめ、途中のキーや別ペインの操作は順番を保つ。
                for _ in 0..31 {
                    if !event::poll(Duration::ZERO)? { break; }
                    match event::read()? {
                        Event::Mouse(next) if next.kind == mouse.kind && pane(next) == target => count += 1,
                        Event::Mouse(next) if !matches!(next.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) => {},
                        next => { pending_event = Some(next); break; }
                    }
                }
                let scroll = |offset: &mut usize, step: usize| {
                    *offset = if mouse.kind == MouseEventKind::ScrollUp {
                        offset.saturating_sub(step)
                    } else {
                        offset.saturating_add(step)
                    };
                };
                if target == 1 && send_preview.is_none() && workspace_view != Workspace::Sessions {
                    if opened.is_some() {
                        let top = detail_top.get_or_insert(detail_first_row);
                        scroll(top, 3 * count);
                    } else {
                        follow_tail = false;
                        scroll(&mut top_row, 3 * count);
                    }
                } else if target == 2 {
                    let offset = match workspace_view {
                        Workspace::Home => &mut home_top,
                        Workspace::Activity => &mut activity_top,
                        Workspace::Comments => &mut comments_top,
                        Workspace::Sessions if !busy => {
                            scroll(&mut session_index, count);
                            session_index = session_index.min(sessions.len());
                            confirm_switch = false;
                            continue;
                        }
                        Workspace::Sessions => continue,
                        Workspace::Skills if skill_diagnostics.is_none() => {
                            scroll(&mut skill_selected, count);
                            continue;
                        }
                        Workspace::Skills | Workspace::Note | Workspace::Git | Workspace::AgentDiff => &mut extra_top,
                    };
                    scroll(offset, 3 * count);
                }
                continue;
            }
            _ => continue,
        };

        if let Some(quit) = quit_keys.handle(key, Instant::now()) {
            if quit && !(commit_job.is_some() && matches!(commit_state, CommitState::Applying)) {
                return Ok(busy);
            }
            continue;
        }
        if key.kind == KeyEventKind::Release {
            continue;
        }

        editor_error = None;

        let cancel_command = composing && key.code == KeyCode::Enter && key.modifiers.is_empty()
            && key.kind == KeyEventKind::Press && input.text.trim() == "/cancel";
        if cancel_key(key) || cancel_command {
            if cancel_command { input = Composer::default(); }
            if turn_active && !cancelling {
                if let Some(cancel) = prompt_cancel.take() { cancel.send()?; }
                cancelling = true;
            }
            continue;
        }

        if send_preview.is_some() {
            match key.code {
                KeyCode::Esc => {
                    send_preview = None;
                    comments_top = 0;
                    continue;
                }
                KeyCode::Enter if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                    if let (Some(chat), Some(prompt)) = (&chat, send_preview.take()) {
                        selected = chat.send(&mut message, prompt)?;
                        opened = None;
                        selection_anchor = None;
                        follow_tail = true;
                        turn_active = true;
                        cancelled = false;
                        turn_message = selected;
                        busy = true;
                    }
                    comments_top = 0;
                    continue;
                }
                KeyCode::PageUp | KeyCode::PageDown => {}
                _ => continue,
            }
        }

        if workspace_view == Workspace::Skills {
            match key.code {
                KeyCode::Esc | KeyCode::Char('?') if skill_diagnostics.is_some() => {
                    skill_diagnostics = None;
                }
                KeyCode::Esc => workspace_view = Workspace::Home,
                KeyCode::Char('?') if key.kind == KeyEventKind::Press
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT) => {
                    skill_diagnostics = Some(workspace::skill_diagnostics().unwrap_or_else(|err| format!("診断できません: {err}")));
                    extra_top = 0;
                }
                KeyCode::PageUp | KeyCode::Up if skill_diagnostics.is_some() => extra_top = extra_top.saturating_sub(5),
                KeyCode::PageDown | KeyCode::Down if skill_diagnostics.is_some() => extra_top = extra_top.saturating_add(5),
                _ if skill_diagnostics.is_some() => {}
                KeyCode::Up => skill_selected = skill_selected.saturating_sub(1),
                KeyCode::Down => skill_selected = skill_selected.saturating_add(1),
                KeyCode::PageUp => skill_selected = skill_selected.saturating_sub(10),
                KeyCode::PageDown => skill_selected = skill_selected.saturating_add(10),
                KeyCode::Tab if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                    let name = match matching_skills(&skills, &skill_name).nth(skill_selected) {
                        Some(skill) if skill.ambiguous => continue,
                        Some(skill) => &skill.name,
                        None => &skill_name,
                    };
                    if input.select_skill(name) {
                        workspace_view = Workspace::Home;
                        workspace_only = false;
                        composing = true;
                    }
                }
                KeyCode::Backspace => { skill_name.pop(); skill_selected = 0; }
                KeyCode::Char(ch) if skill_name_char(ch) && skill_name.len() < 64
                    && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                    skill_name.push(ch);
                    skill_selected = 0;
                }
                _ => {}
            }
            continue;
        }

        if workspace_view == Workspace::Sessions {
            if !busy && key.modifiers.is_empty() {
                match key.code {
                    KeyCode::Esc => {
                        workspace_view = Workspace::Home;
                        confirm_switch = false;
                    }
                    KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp => {
                        let step = if key.code == KeyCode::PageUp { 10 } else { 1 };
                        session_index = session_index.saturating_sub(step);
                        confirm_switch = false;
                    }
                    KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown => {
                        let step = if key.code == KeyCode::PageDown { 10 } else { 1 };
                        session_index = session_index.saturating_add(step).min(sessions.len());
                        confirm_switch = false;
                    }
                    KeyCode::Enter if key.kind == KeyEventKind::Press => {
                        let target = session_index.checked_sub(1).and_then(|index| sessions.get(index));
                        if target.is_some_and(|session| session.id == current_session) {
                            workspace_view = Workspace::Home;
                        } else if !confirm_switch && (!input.text.is_empty() || !comments.is_empty() || quote_preview.is_some()) {
                            confirm_switch = true;
                        } else if let Some(chat) = &chat {
                            let id = target.map(|session| session.id.clone());
                            chat.requests.send(ChatRequest::SwitchSession(id)).map_err(io::Error::other)?;
                            confirm_switch = false;
                            session_error = None;
                            busy = true;
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }

        if let Some(job) = &mut commit_job {
            match key.code {
                KeyCode::Esc if !matches!(commit_state, CommitState::Applying) => {
                    job.approval.take();
                    commit_state = CommitState::Cancelling;
                    extra_top = 0;
                }
                KeyCode::Enter => {
                    let now = Instant::now();
                    let repeated = commit_enter_at.replace(now).is_some_and(|last| now.duration_since(last) < Duration::from_millis(200));
                    if !repeated && commit_plan_visible && key.kind == KeyEventKind::Press && key.modifiers.is_empty()
                        && let Some(approval) = job.approval.take()
                        && approval.send(()).is_ok()
                    {
                        commit_state = CommitState::Applying;
                        extra_top = 0;
                    }
                }
                KeyCode::PageUp => extra_top = extra_top.saturating_sub(10),
                KeyCode::PageDown => extra_top = extra_top.saturating_add(10),
                _ => {}
            }
            continue;
        }

        if push_pending {
            match key.code {
                KeyCode::Esc => push_pending = false,
                KeyCode::Enter if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                    push_pending = false;
                    let mut command = std::process::Command::new("git");
                    command.arg("push");
                    let result = terminal_command(terminal, chat.is_some(), &mut command)?;
                    git_result = Some(command_error("git push", result).unwrap_or_else(|| "git push: 完了".into()));
                    git_text = workspace::git_status().unwrap_or_else(|err| format!("Git: {err}"));
                    extra_top = 0;
                }
                _ => {}
            }
            continue;
        }

        let shortcut = !composing && draft.is_none() && key.kind == KeyEventKind::Press && key.modifiers.is_empty();
        match key.code {
            KeyCode::Char('w') if shortcut && compact && workspace_only => {
                workspace_only = false;
                continue;
            }
            KeyCode::Esc if compact && workspace_only && draft.is_none() => {
                workspace_only = false;
                continue;
            }
            KeyCode::Char('$') if chat.is_some() && !composing && draft.is_none()
                && key.kind == KeyEventKind::Press && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT) => {
                skill_name.clear();
                extra_top = 0;
                skill_selected = 0;
                skill_diagnostics = None;
                skills = workspace::skill_candidates().unwrap_or_default();
                workspace_only = compact;
                workspace_view = Workspace::Skills;
                continue;
            }
            KeyCode::Char('m') if shortcut && !right_area.is_empty() && !busy && workspace_view == Workspace::Git => {
                match crate::fcom::Job::start() {
                    Ok(job) => {
                        commit_job = Some(job);
                        commit_state = CommitState::Planning;
                        commit_enter_at = None;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        git_result = Some("fcom が PATH に見つかりません。".into());
                    }
                    Err(err) => git_result = Some(format!("fcom: {err}")),
                }
                extra_top = 0;
                continue;
            }
            KeyCode::Char('u') if shortcut && !right_area.is_empty() && !busy && workspace_view == Workspace::Git => {
                push_pending = true;
                extra_top = 0;
                continue;
            }
            KeyCode::Char('n') | KeyCode::Char('t') | KeyCode::Char('d') if shortcut => {
                let view = match key.code {
                    KeyCode::Char('n') => Workspace::Note,
                    KeyCode::Char('t') => Workspace::Git,
                    _ => Workspace::AgentDiff,
                };
                workspace_only = compact;
                if workspace_view != view {
                    extra_top = 0;
                    workspace_view = view;
                }
                if view == Workspace::Git {
                    git_text = workspace::git_status().unwrap_or_else(|err| format!("Git: {err}"));
                }
                continue;
            }
            KeyCode::Char('e') if shortcut && !right_area.is_empty() && workspace_view == Workspace::Note && !busy =>
            {
                let path = std::path::Path::new(NOTE_PATH);
                match path.symlink_metadata() {
                    Ok(meta) if meta.is_file() => editor_error = open_editor(terminal, chat.is_some(), path, 1, 1)?,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        editor_error = open_editor(terminal, chat.is_some(), path, 1, 1)?;
                    }
                    _ => editor_error = Some("Note の通常ファイルを開けません".into()),
                }
                continue;
            }
            KeyCode::PageUp | KeyCode::PageDown if right_area.is_empty() && send_preview.is_none() => {
                follow_tail = false;
                let offset = if opened.is_some() { detail_top.get_or_insert(detail_first_row) } else { &mut top_row };
                let step = usize::from(history_area.height).max(1);
                *offset = if key.code == KeyCode::PageUp { offset.saturating_sub(step) } else { offset.saturating_add(step) };
                continue;
            }
            KeyCode::PageUp | KeyCode::PageDown if matches!(workspace_view, Workspace::Note | Workspace::Git | Workspace::AgentDiff) => {
                extra_top = if key.code == KeyCode::PageUp { extra_top.saturating_sub(10) } else { extra_top.saturating_add(10) };
                continue;
            }
            KeyCode::Char('s') if shortcut && !busy => {
                if let Some(chat) = &chat {
                    chat.requests.send(ChatRequest::ListSessions).map_err(io::Error::other)?;
                    workspace_only = compact;
                    workspace_view = Workspace::Sessions;
                    sessions.clear();
                    session_index = 0;
                    session_error = None;
                    confirm_switch = false;
                    busy = true;
                }
                continue;
            }
            KeyCode::Char('b') if shortcut && chat.is_some() && !busy =>
            {
                send_preview = comment_prompt(&message, &comments);
                if send_preview.is_some() {
                    workspace_view = Workspace::Comments;
                    comments_top = 0;
                }
                continue;
            }
            KeyCode::Char('w' | 'p') if shortcut => {
                workspace_only = compact;
                workspace_view = if key.code == KeyCode::Char('w') { Workspace::Home } else { Workspace::Comments };
                continue;
            }
            KeyCode::Char('a') if shortcut && chat.is_some() =>
            {
                workspace_only = compact;
                workspace_view = Workspace::Activity;
                continue;
            }
            KeyCode::PageUp if workspace_view == Workspace::Home => {
                home_top = home_top.saturating_sub(10);
                continue;
            }
            KeyCode::PageDown if workspace_view == Workspace::Home => {
                home_top = home_top.saturating_add(10);
                continue;
            }
            KeyCode::PageUp if workspace_view == Workspace::Activity => {
                activity_top = activity_top.saturating_sub(10);
                continue;
            }
            KeyCode::PageDown if workspace_view == Workspace::Activity => {
                activity_top = activity_top.saturating_add(10);
                continue;
            }
            KeyCode::PageUp => {
                comments_top = comments_top.saturating_sub(10);
                continue;
            }
            KeyCode::PageDown => {
                comments_top = comments_top.saturating_add(10);
                continue;
            }
            _ => {}
        }

        if let Some(text) = draft.as_mut() {
            match key.code {
                KeyCode::Esc => draft = None,
                
                KeyCode::Enter if !text.trim().is_empty() => {
                    if let Some(quote) = quote_preview.take() {
                        if let Some(index) = message.iter().position(|entry| entry.id == quote.message_id) {
                            history_layout.invalidate_from(index);
                        }
                        comments.push(Comment {
                            quote,
                            text: std::mem::take(text),
                        });
                        selection_anchor = None;
                        comments_top = 0;
                        draft = None;
                    }
                }
                
                KeyCode::Backspace => {
                    text.pop();
                }
                
                KeyCode::Char(ch) => text.push(ch),
                _ => ()
            }
            continue;
        }

        if composing {
            if let Some(chat) = &chat {
                match key.code {
                    KeyCode::Esc => composing = false,
                    KeyCode::Enter if key.modifiers.is_empty() => {
                        if !busy && !input.text.trim().is_empty() {
                            let text = std::mem::take(&mut input).text;
                            selected = chat.send(&mut message, text)?;
                            opened = None;
                            selection_anchor = None;
                            follow_tail = true;
                            turn_active = true;
                            cancelled = false;
                            turn_message = selected;
                            busy = true;
                        }
                    }
                    _ => input.edit(key, composer_width),
                }
            }
            continue;
        }

        if compact && workspace_only {
            if chat.is_some() && key.code == KeyCode::Char('i') && shortcut {
                workspace_only = false;
                composing = true;
            }
            continue;
        }

        match (opened, key.code) {
            (_, KeyCode::Char('i'))
                if chat.is_some() && key.kind == KeyEventKind::Press && key.modifiers.is_empty() =>
            {
                composing = true;
            }

            (None, KeyCode::Char('j')) if !message.is_empty() => {
                follow_tail = false;
                if workspace_view == Workspace::AgentDiff { extra_top = 0; }
                selected = (selected + 1).min(message.len() - 1);
                reveal_selection = true;
            }

            (None, KeyCode::Char('k')) if !message.is_empty() => {
                follow_tail = false;
                if workspace_view == Workspace::AgentDiff { extra_top = 0; }
                selected = selected.saturating_sub(1);
                reveal_selection = true;
            }

            (None, KeyCode::Down) => {
                follow_tail = false;
                top_row += 1;
            }
            (None, KeyCode::Up) => {
                follow_tail = false;
                top_row = top_row.saturating_sub(1);
            }

            (None, KeyCode::Enter) if !message.is_empty() && reply_index != Some(selected) => {
                opened = Some(selected);
                cursor = BodyCursor::default();
                detail_top = None;
            }

            (Some(index), KeyCode::Char(key @ ('h' | 'j' | 'k' | 'l'))) => {
                let entry = &message[index];
                let lines = wrap_lines(&entry.text, text_width(&entry.role, viewport_width));
                cursor.move_by_key(&lines, key);
                detail_top = None;
            }

            (Some(index), KeyCode::Char('g')) if !busy && key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                let entry = &message[index];
                let range = selection_anchor.and_then(|anchor| selected_range(
                    &entry.text, text_width(&entry.role, viewport_width), anchor, (cursor.row, cursor.col),
                ));
                let location = range.and_then(|range| entry.text.get(range))
                    .and_then(|text| workspace::code_location(text.trim().trim_matches('`')));
                editor_error = match location {
                    Some((path, line, column)) => match workspace::local_file(std::path::Path::new(path)) {
                        Ok(path) => open_editor(terminal, chat.is_some(), &path, line, column)?,
                        Err(err) => Some(format!("ファイルを開けません: {err}")),
                    },
                    None => Some("path:line[:column] を v で選択してください".into()),
                };
            }

            (Some(_), KeyCode::Char('c')) if quote_preview.is_some() => {
                workspace_view = Workspace::Comments;
                comments_top = 0;
                draft = Some(String::new());
            }

            (Some(index), KeyCode::Enter) => {
                if let Some(anchor) = selection_anchor {
                    let entry = &message[index];
                    quote_preview = selected_range(
                        &entry.text, 
                        text_width(&entry.role, viewport_width),
                        anchor,
                        (cursor.row, cursor.col),
                    )
                    .filter(|range| entry.text.get(range.clone()).is_some_and(|text| text.chars().any(|ch| !ch.is_control())))
                    .map(|byte_range| Quote {
                        message_id: entry.id,
                        byte_range,
                    });
                    if quote_preview.is_some() {
                        workspace_view = Workspace::Comments;
                        comments_top = 0;
                    }
                }
            }

            (Some(_), KeyCode::Char('v')) => {
                quote_preview = None;
                
                selection_anchor = if selection_anchor.is_some() {
                    None
                } else {
                    Some((cursor.row, cursor.col))
                };
            }

            (Some(_), KeyCode::Esc) => {
                quote_preview = None;
                
                if selection_anchor.is_some() {
                    selection_anchor = None;
                } else {
                    opened = None;
                }
            }

            _ => {}
        }
    }
}
