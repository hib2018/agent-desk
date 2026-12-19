mod review;
mod sticky;

use crate::attachment::{Attachment, MAX_ATTACHMENTS, MAX_IMAGE_BYTES};
use crate::workspace::{self, NOTE_PATH, skill_name_char};
use crate::{Message, Role};
use crate::backend::{self, ModelOptions, PermissionRequest, PromptCancel, PromptEvent, PromptRejected, Provider, SessionHistory, SessionInfo, ToolUpdate, terminal_text};
use crate::rex_edit::{ProgramStatus, State as RexState};
use crossterm::{cursor::SetCursorStyle, execute};
use crossterm::event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::style::{Modifier, Style, Color};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph};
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
    Image(serde_json::Value),
    Notice(String),
    Tool(ToolUpdate),
    Permission(PermissionRequest, mpsc::Sender<Option<usize>>),
    Done(Result<bool, String>, Option<String>),
    Sessions(Result<(Vec<SessionRow>, usize), String>),
    ForkTab(Result<(), String>),
    ModelChanged(Result<ModelOptions, String>),
    Switched(
        Result<(String, SessionHistory, backend::Capabilities), String>,
        SessionSwitch,
    ),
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
    Prompt(String, Vec<serde_json::Value>, Option<review::SendCheck>),
    ListSessions,
    SwitchSession(Provider, Option<String>, SessionSwitch),
    Fork(Branch),
    SetModel(String),
}

struct ChatConnection {
    requests: mpsc::Sender<ChatRequest>,
    initial_session: String,
    capabilities: backend::Capabilities,
    events: mpsc::Receiver<ChatEvent>,
    diagnostics: Diagnostics,
}

impl ChatConnection {
    fn send(
        &self,
        history: &mut Vec<Message>,
        text: String,
        attachments: &mut Vec<Attachment>,
        record: Option<review::SendCheck>,
    ) -> io::Result<usize> {
        if !attachments.is_empty() {
            if !self.capabilities.images {
                return Err(io::Error::other("画像添付に対応していません"));
            }
            let encoded: usize = attachments.iter().map(|file| file.size.div_ceil(3) * 4).sum();
            if serde_json::to_vec(&text)?.len() + encoded > 7 * 1024 * 1024 {
                return Err(io::Error::other("本文と添付が送信サイズの上限を超えています"));
            }
        }
        let blocks = attachments
            .iter()
            .map(Attachment::block)
            .collect::<io::Result<Vec<_>>>()?;
        self.requests
            .send(ChatRequest::Prompt(text.clone(), blocks, record))
            .map_err(io::Error::other)?;
        let id = history.len();
        history.push(Message { id, role: Role::User, text, attachments: std::mem::take(attachments) });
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
        kind: Some("read".into()), target: Some("src/tui.rs".into()), status: Some("in_progress".into()),
    });
    record_tool(&mut tools, ToolUpdate {
        id: "one".into(), starts_call: false, title: None, target: None, kind: None, status: Some("completed".into()),
    });
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].title.as_deref(), Some("ファイルを読む"));
    assert_eq!(tools[0].status.as_deref(), Some("completed"));
    assert_eq!(tools[0].target.as_deref(), Some("src/tui.rs"));
}

pub fn run_chat(target: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    let (diagnostics, log) = Diagnostics::open()?;
    let (mut session, history) = backend::connect(Some(log), Some(workspace::note_instructions()), target)
        .map_err(|err| io::Error::other(format!("{err}（fx の診断ログ: {:?}）", diagnostics.path)))?;
    let abort = session.abort_handle();
    let external_abort = std::sync::Arc::new(std::sync::Mutex::new(None::<backend::Abort>));
    let active_abort = external_abort.clone();
    let capabilities = session.capabilities();
    let initial_session = session.id().to_owned();
    let (requests, incoming) = mpsc::channel();
    let (outgoing, events) = mpsc::channel();
    outgoing
        .send(ChatEvent::Switched(
            Ok((initial_session.clone(), history, capabilities)),
            SessionSwitch::Ordinary,
        ))
        .map_err(io::Error::other)?;

    // バックエンドの応答待ちで画面操作を止めないよう、通信は別スレッドに任せる。
    let worker = std::thread::spawn(move || {
        let mut external: Option<Box<dyn backend::AgentBackend>> = None;
        let mut active_provider = Provider::Fx;
        let mut disconnected = false;
        for request in incoming {
            let (message, attachments, record) = match request {
                ChatRequest::Prompt(message, attachments, record) => (message, attachments, record),
                ChatRequest::ListSessions => {
                    let result = session
                        .list_sessions()
                        .and_then(|mut entries| {
                            entries.retain(|row| matches!(Provider::split(&row.id), Ok((Provider::Fx, _))));
                            entries.extend(known_sessions()?);
                            let branches = entries
                                .iter()
                                .filter_map(|entry| {
                                    read_branch(&entry.id)
                                        .ok()
                                        .flatten()
                                        .map(|branch| (entry.id.clone(), branch))
                                })
                                .collect();
                            let (mut rows, grouped) = session_rows(entries, &branches);
                            for row in &mut rows {
                                row.alias = row.read_alias().ok();
                            }
                            Ok((rows, grouped))
                        })
                        .map_err(|err| err.to_string());
                    if outgoing.send(ChatEvent::Sessions(result)).is_err() {
                        break;
                    }
                    continue;
                }
                ChatRequest::SetModel(id) => {
                    let result = external
                        .as_mut()
                        .unwrap_or(&mut session)
                        .set_model(&id)
                        .map_err(|err| err.to_string());
                    if outgoing.send(ChatEvent::ModelChanged(result)).is_err() {
                        break;
                    }
                    continue;
                }
                ChatRequest::Fork(branch) => {
                    let created = (|| -> Result<_, Box<dyn std::error::Error>> {
                        let data = branch.encode()?;
                        let id = session.fork(&branch.parent)?;
                        branch_path(&id).and_then(|path| write_private_state(&path, &data))
                            .map_err(|err| format!("分岐 {id} の情報を保存できません: {err}"))?;
                        Ok(id)
                    })().map_err(|err| err.to_string());
                    let event = if let Some(anchor) = crate::rex_edit::anchor() {
                        ChatEvent::ForkTab(created.and_then(|id| {
                            crate::rex_edit::open_chat_tab(&anchor, &id)
                                .map_err(|err| format!("分岐 {id} のタブを開けません。s から開き直せます: {err}"))
                        }))
                    } else {
                        ChatEvent::Switched(
                            created.and_then(|id| {
                                session
                                    .switch_session(Some(id.clone()))
                                    .map(|history| (id.clone(), history, session.capabilities()))
                                    .map_err(|err| format!("分岐 {id} を開けません: {err}"))
                            }),
                            SessionSwitch::Ordinary,
                        )
                    };
                    if outgoing.send(event).is_err() { break; }
                    continue;
                }
                ChatRequest::SwitchSession(provider, target, intent) => {
                    let result = (|| -> backend::BackendResult<_> {
                        let (id, history, caps, replacement) = if provider == Provider::Fx {
                            let history = session.switch_session(target)?;
                            (session.id().to_owned(), history, session.capabilities(), None)
                        } else {
                            let (next, history) = provider.connect_external(target)?;
                            let id = provider.key(next.id());
                            let caps = next.capabilities();
                            let saved = comment_path(&id).and_then(|path| {
                                if caps.resume {
                                    write_private_state(
                                        &path.with_extension("session"),
                                        std::env::current_dir()?.as_os_str().as_encoded_bytes(),
                                    )
                                } else {
                                    Ok(())
                                }
                            });
                            if let Err(err) = saved {
                                let _ = next.close();
                                return Err(err.into());
                            }
                            (id, history, caps, Some(next))
                        };
                        active_provider = provider;
                        disconnected = false;
                        *active_abort.lock().unwrap() = replacement.as_ref().map(|s| s.abort_handle());
                        if let Some(old) = std::mem::replace(&mut external, replacement) {
                            let _ = old.close();
                        }
                        Ok((id, history, caps))
                    })()
                    .map_err(|err| format!("{}: {err}", provider.label()));
                    if outgoing.send(ChatEvent::Switched(result, intent)).is_err() {
                        break;
                    }
                    continue;
                }
            };
            if disconnected {
                let error = "接続が切れました。会話を再開するか、別の宛先を選んでください";
                if outgoing.send(ChatEvent::Done(Err(error.into()), None)).is_err() {
                    break;
                }
                continue;
            }
            let mut filter = ReplyFilter::default();
            let emit = |event| outgoing.send(event).map_err(io::Error::other);
            let before = record.as_ref().map(|_| crate::agent_diff::Snapshot::capture());
            // 作業ツリー取得中にも提案や判定が書き換わるため、通信の直前に再照合する。
            if let Some(check) = record {
                let id = active_provider.key(external.as_ref().unwrap_or(&session).id());
                if let Err(err) = check.validate(&id, &message) {
                    if outgoing.send(ChatEvent::Done(Err(err.to_string()), None)).is_err() {
                        break;
                    }
                    continue;
                }
            }
            let is_fx = external.is_none();
            let result = external.as_mut().unwrap_or(&mut session).prompt(
                &message,
                attachments,
                &mut |event| match event {
                    PromptEvent::Started(cancel) => emit(ChatEvent::Started(cancel)),
                    PromptEvent::Text(text) if is_fx => filter.push(text, emit),
                    PromptEvent::Text(text) => emit(ChatEvent::Text(text.to_owned())),
                    PromptEvent::Image(image) => {
                        if let Some(event) = std::mem::take(&mut filter).finish() { emit(event)?; }
                        emit(ChatEvent::Image(image.clone()))
                    }
                    PromptEvent::Tool(tool) => {
                        if tool.starts_call && let Some(event) = std::mem::take(&mut filter).finish() {
                            emit(event)?;
                        }
                        emit(ChatEvent::Tool(tool))
                    }
                },
                &mut |request| {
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
            disconnected = result.as_ref().is_err_and(|err| !err.is::<PromptRejected>());
            let refused = matches!(
                result.as_ref().err().and_then(|err| err.downcast_ref::<PromptRejected>()),
                Some(PromptRejected::BeforeTurn(_))
            );
            let diff = before.filter(|_| !refused).map(|snapshot| {
                snapshot
                    .and_then(crate::agent_diff::Snapshot::finish)
                    .unwrap_or_else(|err| format!("比較不能: {err}"))
            });
            if outgoing
                .send(ChatEvent::Done(result.map_err(|e| e.to_string()), diff))
                .is_err()
            {
                break;
            }
        }
        if let Some(other) = external {
            let _ = other.close();
        }
        session
    });

    let result = run_screen(
        Vec::new(),
        Some(ChatConnection {
            requests,
            initial_session,
            events,
            diagnostics,
            capabilities,
        }),
    );
    // 応答待ちで終了するときは、通信スレッドを待つ前に子プロセスを止める。
    let interrupted = !matches!(result, Ok(false));
    if interrupted {
        if let Some(stop) = external_abort.lock().unwrap().take() {
            let _ = stop();
        }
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

fn open_leaf(
    terminal: &mut ratatui::DefaultTerminal,
    live: bool,
    busy: bool,
    job: &mut Option<crate::rex_edit::Job<()>>,
    document: crate::leaf::Document,
) -> io::Result<Option<String>> {
    if job.is_some() { return Ok(Some("Leaf のペインを先に閉じてください".into())); }
    if let Some(anchor) = crate::rex_edit::anchor() {
        *job = Some(crate::rex_edit::Job::spawn(move |cancelled| {
            let preview = crate::leaf::Preview::prepare(document)?;
            crate::rex_edit::float(&anchor, preview.title, &std::env::current_dir()?, &preview.command, cancelled, true)?;
            Ok(())
        }));
        return Ok(None);
    }
    if busy { return Ok(Some("応答が終わってから Leaf を開いてください".into())); }
    match crate::leaf::Preview::prepare(document) {
        Ok(mut preview) => Ok(command_error("Leaf", terminal_command(terminal, live, &mut preview.command)?)),
        Err(err) => Ok(Some(format!("Leaf: {err}"))),
    }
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

#[derive(Clone, PartialEq, Eq)]
struct Quote {
    message_id: usize,
    byte_range: Range<usize>,
}

struct Comment {
    quote: Quote,
    text: String,
}

const COMMENT_LIMIT: u64 = 1024 * 1024;

fn workspace_state() -> io::Result<PathBuf> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    std::env::current_dir()?.hash(&mut hash);
    Ok(state_dir()?.join(format!("workspace-{:016x}", hash.finish())))
}

fn comment_path(session: &str) -> io::Result<PathBuf> {
    let (provider, id) = Provider::split(session)?;
    Ok(workspace_state()?.join(provider.label()).join(format!("{id}.json")))
}

fn saved_path(session: &str, extension: &str) -> io::Result<PathBuf> {
    let path = comment_path(session)?.with_extension(extension);
    // 旧形式には接続先がないため、fx の読み込みにだけ使う。
    if Provider::split(session)?.0 == Provider::Fx && !path.try_exists()? {
        let legacy = state_dir()?.join(format!("{session}.{extension}"));
        if legacy.try_exists()? {
            return Ok(legacy);
        }
    }
    Ok(path)
}

fn known_sessions() -> io::Result<Vec<SessionInfo>> {
    let mut rows = Vec::new();
    for &provider in Provider::ALL.iter().filter(|p| **p != Provider::Fx) {
        let folder = workspace_state()?.join(provider.label());
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "session") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let key = provider.key(id);
            if Provider::split(&key).is_err() {
                continue;
            }
            let mut cwd = String::new();
            File::open(&path)?.take(8192).read_to_string(&mut cwd)?;
            if std::path::Path::new(&cwd) != std::env::current_dir()? {
                continue;
            }
            let updated_at = entry
                .metadata()?
                .modified()?
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|s| s.as_secs() as i64);
            rows.push(SessionInfo {
                id: key,
                title: format!("{} · {id}", provider.label()),
                updated_at,
            });
        }
    }
    rows.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
    Ok(rows)
}

fn state_dir() -> io::Result<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .ok_or_else(|| io::Error::other("状態ディレクトリを決定できません"))?;
    Ok(state.join("agent-desk"))
}

fn save_comments(path: &std::path::Path, comments: &[Comment], messages: &[Message]) -> io::Result<()> {
    let entries: Vec<_> = comments.iter().filter_map(|comment| {
        quote_text(messages, &comment.quote).map(|quote| (comment.quote.message_id,
            comment.quote.byte_range.start, comment.quote.byte_range.end, &comment.text, quote))
    }).collect();
    let data = serde_json::to_vec(&entries)?;
    if data.len() as u64 > COMMENT_LIMIT { return Err(io::Error::other("コメントの保存上限を超えています")); }
    write_private_state(path, &data)
}

fn write_private_state(path: &std::path::Path, data: &[u8]) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    let mut file = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        file.mode(0o600);
    }
    builder.recursive(true).create(path.parent().unwrap())?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let temp = path.with_extension(format!("{}-{stamp}.tmp", std::process::id()));
    let mut file = file.write(true).create_new(true).open(&temp)?;
    let result = io::Write::write_all(&mut file, data).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() { let _ = std::fs::remove_file(&temp); }
    result
}

struct Branch {
    parent: String,
    user: bool,
    text: String,
    range: Range<usize>,
}

impl Branch {
    fn quote(&self) -> &str { &self.text[self.range.clone()] }

    fn encode(&self) -> io::Result<Vec<u8>> {
        let data = serde_json::to_vec(&(&self.parent, self.user, &self.text, self.range.start, self.range.end))?;
        if data.len() as u64 > COMMENT_LIMIT { return Err(io::Error::other("分岐元の発言が保存上限を超えています")); }
        Ok(data)
    }

    fn locate(&self, messages: &[Message]) -> Option<(usize, Range<usize>)> {
        let same_role = || messages.iter().enumerate().filter(|(_, entry)| (entry.role == Role::User) == self.user);
        let mut exact = same_role().filter(|(_, entry)| entry.text == self.text);
        if let Some((index, _)) = exact.next() {
            return exact.next().is_none().then(|| (index, self.range.clone()));
        }
        if self.range.is_empty() { return None; }
        // 再生時に発言の境界が変わっても、引用が一意なら復元できる。
        let mut matches = same_role().flat_map(|(index, entry)| {
            entry.text.match_indices(self.quote()).map(move |(at, text)| (index, at..at + text.len()))
        });
        let found = matches.next()?;
        matches.next().is_none().then_some(found)
    }
}

fn branch_path(session: &str) -> io::Result<PathBuf> {
    Ok(comment_path(session)?.with_extension("branch.json"))
}

fn read_branch(session: &str) -> io::Result<Option<Branch>> {
    let file = match File::open(saved_path(session, "branch.json")?) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    file.take(COMMENT_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > COMMENT_LIMIT { return Err(io::Error::other("分岐情報が大きすぎます")); }
    let (parent, user, text, start, end): (String, bool, String, usize, usize) = serde_json::from_slice(&bytes)?;
    branch_path(&parent)?;
    // 空範囲は発言だけを指し、旧形式の引用付き分岐も読み込む。
    if parent == session || ((start, end) != (0, 0) && !text.get(start..end).is_some_and(|quote| !quote.trim().is_empty())) {
        return Err(io::Error::other("分岐元の情報が不正です"));
    }
    Ok(Some(Branch { parent, user, text, range: start..end }))
}

enum SessionSwitch {
    Ordinary,
    Origin(Branch),
    Handoff,
    Peer(usize),
}

struct SessionRow {
    entry: SessionInfo,
    tree: Option<String>,
    alias: Option<String>,
    parent: Option<usize>,
    folded: bool,
    legacy_quote: Option<String>,
}

impl SessionRow {
    fn title(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.entry.title)
    }

    fn read_alias(&self) -> io::Result<String> {
        let mut title = String::new();
        File::open(saved_path(&self.entry.id, "title")?)?
            .take(241).read_to_string(&mut title)?;
        if title.len() > 240 || title.trim().is_empty() || title.chars().any(char::is_control) {
            return Err(io::Error::other("表示名が不正です"));
        }
        Ok(title)
    }

    fn rename(&mut self, title: &str) -> io::Result<()> {
        let path = comment_path(&self.entry.id)?.with_extension("title");
        let title = title.trim();
        if title.is_empty() {
            write_private_state(&path, b"")?;
            self.alias = None;
        } else {
            write_private_state(&path, title.as_bytes())?;
            self.alias = Some(title.to_owned());
        }
        Ok(())
    }
}

#[derive(Default)]
struct SessionFilter {
    query: String,
    searching: bool,
    rename: Option<String>,
}

impl SessionFilter {
    fn visible(&self, rows: &[SessionRow]) -> Vec<usize> {
        let query = self.query.to_lowercase();
        if !query.is_empty() {
            return rows.iter().enumerate().filter_map(|(i, row)| {
                row.title().to_lowercase().contains(&query).then_some(i)
            }).collect();
        }
        let mut hidden = vec![false; rows.len()];
        let mut visible = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            if row.parent.is_some_and(|p| hidden[p] || rows[p].folded) {
                hidden[i] = true;
            } else {
                visible.push(i);
            }
        }
        visible
    }

    fn editing(&self) -> bool { self.searching || self.rename.is_some() }

    fn edit(&mut self, text: Option<&str>, index: &mut usize) -> Result<(), String> {
        let value = if let Some(title) = &mut self.rename {
            title
        } else {
            *index = 1;
            &mut self.query
        };
        if let Some(text) = text {
            if value.len() + text.len() > 240 || text.chars().any(char::is_control) {
                return Err("1行・240バイト以内で入力してください".into());
            }
            value.push_str(text);
        } else {
            value.pop();
        }
        Ok(())
    }
}

fn session_rows(entries: Vec<SessionInfo>, branches: &BTreeMap<String, Branch>) -> (Vec<SessionRow>, usize) {
    let mut remaining: BTreeMap<_, _> = entries.into_iter().enumerate().map(|(i, entry)| (entry.id.clone(), (i, entry))).collect();
    let mut children = BTreeMap::<&str, Vec<&str>>::new();
    for (id, branch) in branches {
        if remaining.contains_key(id) && remaining.contains_key(&branch.parent) {
            children.entry(&branch.parent).or_default().push(id);
        }
    }
    for siblings in children.values_mut() { siblings.sort_by_key(|id| remaining[*id].0); }
    let mut roots: Vec<_> = children.keys().copied().filter(|id| {
        !branches.get(*id).is_some_and(|branch| remaining.contains_key(&branch.parent))
    }).collect();
    roots.sort_by_key(|id| remaining[*id].0);
    let mut rows = Vec::new();
    for root in roots {
        let mut stack = vec![(root, String::new(), true, None)];
        while let Some((id, indent, last, parent)) = stack.pop() {
            let Some((_, entry)) = remaining.remove(id) else { continue; };
            let tree = if id == root {
                "main  ".to_owned()
            } else {
                format!("{indent}{}", if last { "└─ " } else { "├─ " })
            };
            let legacy_quote = branches.get(id).filter(|b| !b.range.is_empty()).map(|b| {
                terminal_text(&b.quote().split_whitespace().collect::<Vec<_>>().join(" ")).chars().take(48).collect()
            });
            let index = rows.len();
            rows.push(SessionRow { entry, tree: Some(tree), alias: None, parent, folded: false, legacy_quote });
            if let Some(siblings) = children.get(id) {
                let mut next = indent;
                if id != root && next.chars().count() < 18 { next.push_str(if last { "   " } else { "│  " }); }
                stack.extend(siblings.iter().enumerate().rev().map(|(i, child)| (*child, next.clone(), i + 1 == siblings.len(), Some(index))));
            }
        }
    }
    let grouped = rows.len();
    let mut others: Vec<_> = remaining.into_values().collect();
    others.sort_by_key(|(i, _)| *i);
    rows.extend(others.into_iter().map(|(_, entry)| SessionRow { entry, tree: None, alias: None, parent: None, folded: false, legacy_quote: None }));
    (rows, grouped)
}

#[test]
fn branch_tree_groups_nested_sessions_without_hiding_unrelated_sessions() {
    let branch = |parent: &str, text: &str| Branch { parent: parent.into(), user: false, text: text.into(), range: 0..text.len() };
    let entries = ["nested", "other", "latest", "first", "root"].into_iter().map(|id| SessionInfo {
        id: id.into(), title: id.into(), updated_at: None,
    }).collect();
    let branches = BTreeMap::from([
        ("first".into(), branch("root", "First")),
        ("latest".into(), branch("root", "Latest")),
        ("nested".into(), branch("latest", "Nested")),
    ]);
    let (mut rows, grouped) = session_rows(entries, &branches);
    assert_eq!(grouped, 4);
    let mut filter = SessionFilter::default();
    rows[1].folded = true;
    assert_eq!(filter.visible(&rows), [0, 1, 3, 4]);
    rows[0].folded = true;
    assert_eq!(filter.visible(&rows), [0, 4]);
    rows[2].alias = Some("別案 API".into());
    filter.query = "案 api".into();
    assert_eq!(filter.visible(&rows), [2]);
    assert_eq!(rows[2].legacy_quote.as_deref(), Some("Nested"));
    assert_eq!(rows.iter().map(|row| (row.entry.id.as_str(), row.tree.as_deref())).collect::<Vec<_>>(), [
        ("root", Some("main  ")), ("latest", Some("├─ ")), ("nested", Some("│  └─ ")),
        ("first", Some("└─ ")), ("other", None),
    ]);
}

#[test]
fn branch_origin_restores_wrapped_quote_without_guessing_between_matches() {
    let branch = Branch { parent: "root".into(), user: false, text: "a引用z".into(), range: 1..7 };
    let entry = |id, text: &str| Message { id, role: Role::Agent, text: text.into(), attachments: Vec::new() };
    let mut messages = vec![entry(0, "別の引用"), entry(1, "a引用z")];
    assert_eq!(branch.locate(&messages), Some((1, 1..7)));
    assert_eq!(quote_positions(&messages[1].text, 3, 1..7), Some(((0, 1), (1, 0))));
    messages[1].text = "引用".into();
    assert!(branch.locate(&messages).is_none());
    messages.remove(0);
    assert_eq!(branch.locate(&messages), Some((0, 0..6)));
}

fn restore_comments(path: &std::path::Path, messages: &[Message]) -> io::Result<(Vec<Comment>, usize)> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    file.take(COMMENT_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > COMMENT_LIMIT { return Err(io::Error::other("コメントの読み込み上限を超えています")); }
    let entries: Vec<(usize, usize, usize, String, String)> = serde_json::from_slice(&bytes)?;
    let count = entries.len();
    let comments: Vec<_> = entries.into_iter().filter_map(|(message_id, start, end, comment, text)| {
        let saved = Quote { message_id, byte_range: start..end };
        if quote_text(messages, &saved) == Some(text.as_str()) { return Some(Comment { quote: saved, text: comment }); }
        if text.is_empty() { return None; }
        // 履歴の発言境界が変わっても、引用が一意なら安全に結び直せる。
        let mut matches = messages.iter().flat_map(|entry| entry.text.match_indices(text.as_str()).map(move |(at, value)| {
            Quote { message_id: entry.id, byte_range: at..at + value.len() }
        }));
        let quote = matches.next()?;
        if matches.next().is_some() { return None; }
        Some(Comment { quote, text: comment })
    }).collect();
    let omitted = count - comments.len();
    Ok((comments, omitted))
}

#[test]
fn comments_survive_history_index_changes_without_guessing_ambiguous_quotes() {
    let path = std::env::temp_dir().join(format!("agent-desk-comments-test-{}.json", std::process::id()));
    let mut entries = vec![Message { id: 0, role: Role::Agent, text: "元の引用".into(), attachments: Vec::new() }];
    let comment = Comment { quote: Quote { message_id: 0, byte_range: 0..entries[0].text.len() }, text: "確認".into() };
    save_comments(&path, &[comment], &entries).unwrap();
    entries[0].id = 2;
    let (restored, omitted) = restore_comments(&path, &entries).unwrap();
    assert_eq!((restored[0].quote.message_id, restored[0].text.as_str(), omitted), (2, "確認", 0));
    entries.push(Message { id: 3, role: Role::Agent, text: "元の引用".into(), attachments: Vec::new() });
    let (restored, omitted) = restore_comments(&path, &entries).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(restored.is_empty());
    assert_eq!(omitted, 1);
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
        let phase = (elapsed.as_millis() / 130 % 8) as usize;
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
    assert_eq!(line(129), line(0));
    for (phase, lit) in [0, 1, 2, 3, 4, 3, 2, 1, 0].into_iter().enumerate() {
        let frame = line(phase as u64 * 130);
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
        tools.push(ToolUpdate { id: id.into(), starts_call: true, title: None, target: None, kind: Some(kind.into()), status: Some(status.into()) });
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
    Block::default().title(title).title_style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))
        .borders(Borders::LEFT)
        .border_style(Style::default().fg(Color::DarkGray))
        .padding(Padding::horizontal(1))
}

fn panel_lines(text: &str, width: usize) -> impl Iterator<Item = Line<'static>> {
    wrap_lines(text.trim_end_matches('\n'), width).into_iter().map(Line::raw)
}

fn append_section(lines: &mut Vec<Line<'static>>, width: usize, title: &str, body: &str) {
    section_heading(lines, width, Color::Cyan, title);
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

fn workspace_navigation(
    view: Workspace,
    compact: bool,
    live: bool,
    width: usize,
    focus: Style,
) -> Vec<Line<'static>> {
    if matches!(
        view,
        Workspace::Review | Workspace::Skills | Workspace::Sessions | Workspace::Models
    ) {
        return Vec::new();
    }
    let entries = [
        if compact {
            (Workspace::Home, "Esc", "会話")
        } else {
            (Workspace::Home, "w", "ホーム")
        },
        (Workspace::Sessions, "s", "セッション"),
        (Workspace::Comments, "p", "コメント"),
        (Workspace::Activity, "a", "ログ"),
        (Workspace::Note, "n", "Note"),
        (Workspace::Git, "t", "Git"),
        (Workspace::Spec, "d", "仕様差分"),
        (Workspace::Review, "r", "レビュー"),
        (Workspace::Skills, "$", "スキル"),
        (Workspace::Models, "M", "モデル"),
    ];
    let entries: Vec<_> = entries
        .into_iter()
        .filter(|(target, _, _)| {
            (live
                || !matches!(
                    target,
                    Workspace::Sessions
                        | Workspace::Activity
                        | Workspace::Skills
                        | Workspace::Models
                ))
                && !(view == Workspace::Spec && *target == Workspace::Review)
        })
        .collect();
    let mut columns = 5;
    let mut widths = [0; 5];
    loop {
        widths.fill(0);
        for (i, &(_, key, label)) in entries.iter().enumerate() {
            let cell = &mut widths[i % columns];
            *cell = (*cell).max(key.len() + 1 + Span::raw(label).width());
        }
        if columns == 1 || widths.iter().sum::<usize>() + 2 * columns <= width {
            break;
        }
        columns -= 1;
    }
    let extra = width.saturating_sub(widths.iter().sum::<usize>() + 2 * columns);
    let mut lines = Vec::new();
    for row in entries.chunks(columns) {
        let mut line = Line::default();
        for (i, &(target, key, label)) in row.iter().enumerate() {
            let active = target == view && !(compact && view == Workspace::Home);
            let style = if active {
                focus.add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let key_style = if active { style } else { style.fg(Color::Cyan) };
            let start = widths[..i].iter().sum::<usize>()
                + i * 2
                + i * extra / columns
                + usize::from(width >= 14);
            line.spans
                .push(Span::raw(" ".repeat(start.saturating_sub(line.width()))));
            line.spans.push(Span::styled(format!("{key} "), key_style));
            line.spans.push(Span::styled(label, style));
        }
        if line.width() > width {
            lines.extend(panel_lines(&line.to_string(), width.max(1)));
        } else {
            lines.push(line);
        }
    }
    lines
}

fn section_heading(lines: &mut Vec<Line<'static>>, width: usize, color: Color, title: &str) {
    if !lines.is_empty() {
        lines.push(Line::default());
    }
    let accent = Style::default().fg(color).add_modifier(Modifier::BOLD);
    let mut heading = Line::styled(format!("▌ {title}  "), accent);
    if heading.width() > width {
        lines.extend(panel_lines(title, width).map(|line| line.style(accent)));
    } else {
        let rule = "─".repeat(width - heading.width());
        heading
            .spans
            .push(Span::styled(rule, Style::default().fg(Color::DarkGray)));
        lines.push(heading);
    }
}

fn picker_row(mut line: Line<'static>, selected: bool, focus: Style) -> Line<'static> {
    let marker = if selected { "› " } else { "  " };
    line.spans
        .insert(0, Span::styled(marker, Style::default().fg(Color::Cyan)));
    if selected {
        line.style(focus.add_modifier(Modifier::BOLD))
    } else {
        line
    }
}

fn git_status_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    let mut rows = text.lines();
    let Some(branch) = rows.next().and_then(|s| s.strip_prefix("## ")) else {
        return panel_lines(text, width).collect();
    };
    let mut lines = Vec::new();
    section_heading(&mut lines, width, Color::Cyan, "ブランチ");
    lines.extend(panel_lines(branch, width));
    section_heading(
        &mut lines,
        width,
        Color::Magenta,
        &format!("変更 · {} 件", rows.clone().count()),
    );
    for row in rows {
        let color = match row.as_bytes().get(..2) {
            Some(b"??") => Color::Blue,
            Some(code) if code.contains(&b'U') || code.contains(&b'D') || code == b"AA" => {
                Color::Red
            }
            Some(code) if code[1] != b' ' => Color::Yellow,
            _ => Color::Green,
        };
        lines.extend(panel_lines(row, width).map(|line| line.style(Style::default().fg(color))));
    }
    lines
}

#[test]
fn git_status_keeps_index_columns_and_paths() {
    let lines = git_status_lines("## main...origin/main\n M src/main.rs\n?? test file\n", 32);
    assert_eq!(lines[1].to_string(), "main...origin/main");
    assert!(lines[3].to_string().contains("変更 · 2 件"));
    assert_eq!(lines[4].to_string(), " M src/main.rs");
    assert_eq!(lines[5].to_string(), "?? test file");
    assert_ne!(lines[4].style.fg, lines[5].style.fg);
    assert_eq!(
        git_status_lines("Git: error", 32)[0].to_string(),
        "Git: error"
    );
}

fn home_shortcuts(
    lines: &mut Vec<Line<'static>>,
    width: usize,
    color: Color,
    title: &'static str,
    items: &[(&'static str, &'static str)],
) {
    section_heading(lines, width, color, title);
    let key_width = items
        .iter()
        .map(|(key, _)| key.chars().count())
        .max()
        .unwrap_or(0)
        .max(5);
    let columns = if width >= 52 { 2 } else { 1 };
    let key_style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    let mut line = Line::default();
    for &(key, label) in items {
        let size = 2 + key_width + 2 + Span::raw(label).width();
        if !line.spans.is_empty() && (columns == 1 || size > width / 2 || line.width() > width / 2)
        {
            lines.push(std::mem::take(&mut line));
        }
        if size > width {
            lines.extend(panel_lines(&format!("{key}  {label}"), width));
            continue;
        }
        let pad = if line.spans.is_empty() {
            2
        } else {
            width / 2 - line.width() + 2
        };
        line.spans.push(Span::raw(" ".repeat(pad)));
        line.spans
            .push(Span::styled(format!("{key:<key_width$}  "), key_style));
        line.spans.push(Span::raw(label));
    }
    if !line.spans.is_empty() {
        lines.push(line);
    }
}

fn home_cards(
    width: usize,
    live: bool,
    five_hours: Option<u8>,
    week: Option<u8>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if live {
        section_heading(&mut lines, width, Color::Cyan, "Codex 利用枠・残り");
        for (label, remaining) in [("5時間", five_hours), ("週間 ", week)] {
            let percent = remaining.map_or_else(|| "—".to_owned(), |value| format!("{value}%"));
            if width < 22 {
                lines.extend(panel_lines(&format!("{label}  {percent}"), width));
                continue;
            }
            let length = width - 15;
            let filled = (length * usize::from(remaining.unwrap_or(0).min(100)) + 50) / 100;
            lines.push(Line::from(vec![
                Span::raw(format!("  {label}  ")),
                Span::styled("━".repeat(filled), Style::default().fg(Color::Cyan)),
                Span::styled(
                    "─".repeat(length - filled),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    format!("  {percent:>4}"),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        home_shortcuts(
            &mut lines,
            width,
            Color::Blue,
            "会話",
            &[
                ("i", "入力"),
                ("Esc", "入力を抜ける"),
                ("Enter", "送信"),
                ("f", "会話を分岐"),
            ],
        );
    }
    let mut quotes = vec![
        ("j/k", "発言を選択"),
        ("Enter", "発言を開く"),
        ("hjkl", "カーソル移動"),
        ("v", "範囲選択"),
        ("Y", "原文をコピー"),
        ("Enter", "引用を開く"),
    ];
    if live {
        quotes.extend([("y", "返信の下書き"), ("z", "付箋")]);
    }
    quotes.push(("c", "コメントを保存"));
    if live {
        quotes.push(("b", "保存済みコメントを一括送信"));
    }
    home_shortcuts(&mut lines, width, Color::Magenta, "引用・コメント", &quotes);
    let preview = [
        ("D", "Leaf 差分"),
        ("L", "Leaf 応答"),
        ("g", "コード位置を開く"),
        ("o", "リンク・画像"),
        ("R", "元の提案を確認"),
    ];
    home_shortcuts(&mut lines, width, Color::Green, "プレビュー・コード", if live { &preview } else { &preview[..4] });
    home_shortcuts(
        &mut lines,
        width,
        Color::Cyan,
        "共通",
        &[("PgUp/PgDn", "スクロール"), ("Ctrl+C ×2", "終了")],
    );
    lines
}

#[test]
fn home_layout_fits_and_keeps_actions_and_quota_visible() {
    for width in 10..=90 {
        let lines = home_cards(width, true, Some(100), Some(74));
        assert!(lines.iter().all(|line| line.width() <= width), "{width}");
    }
    let lines = home_cards(61, true, Some(100), Some(74));
    assert!(lines[1].to_string().ends_with("100%"));
    assert!(lines[2].to_string().ends_with(" 74%"));
    assert_eq!(lines[2].to_string().matches('━').count(), 34);
    assert!(
        lines
            .iter()
            .any(|l| l.to_string().contains("保存済みコメントを一括送信"))
    );
    assert!(
        lines
            .iter()
            .any(|l| l.to_string().contains("入力を抜ける") && l.to_string().contains("i "))
    );
    assert!(
        !home_cards(61, false, None, None)
            .iter()
            .any(|l| l.to_string().contains("付箋"))
    );
}

#[test]
fn workspace_navigation_marks_active_and_avoids_conflicting_keys() {
    let focus = Style::default().bg(Color::DarkGray);
    let lines = workspace_navigation(Workspace::Note, true, true, 44, focus);
    assert!(lines.iter().all(|line| line.width() <= 44));
    let note = lines
        .iter()
        .flat_map(|line| &line.spans)
        .find(|span| span.content == "Note")
        .unwrap();
    assert_eq!(note.style.bg, focus.bg);
    let spec = workspace_navigation(Workspace::Spec, false, true, 44, focus);
    assert!(
        !spec
            .iter()
            .any(|line| line.to_string().contains("レビュー"))
    );
    let home = workspace_navigation(Workspace::Home, false, true, 60, focus);
    assert_eq!(home.len(), 2);
    assert!(home[1].to_string().contains("M モデル"));
    assert!(workspace_navigation(Workspace::Sessions, true, true, 44, focus).is_empty());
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
                    line.spans.insert(0, Span::raw("▋ "));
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
    assert_eq!(render(&Role::Agent, 6), ["▋ xy", "▋ x"]);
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

fn quote_positions(text: &str, width: usize, range: Range<usize>) -> Option<((usize, usize), (usize, usize))> {
    let lines = wrap_glyphs(text, width);
    let mut positions = lines.iter().enumerate().flat_map(|(row, line)| {
        line.iter().enumerate().filter(|(_, glyph)| glyph.start < range.end && range.start < glyph.end)
            .map(move |(col, _)| (row, col))
    });
    let first = positions.next()?;
    Some((first, positions.last().unwrap_or(first)))
}

fn wrap_lines(text: &str, width: usize) -> Vec<String> {
    wrap_glyphs(text, width)
        .into_iter()
        .map(|line| line.into_iter().map(|range| &text[range]).collect())
        .collect()
}

fn reflow_detail(text: &str, old_width: usize, new_width: usize, top: usize, cursor: &mut BodyCursor, anchor: &mut Option<(usize, usize)>) -> usize {
    let rows = |width| wrap_glyphs_by(text, width, |range| Span::raw(&text[range.clone()]).width());
    let old = rows(old_width);
    let new = rows(new_width);
    let map = |(row, col): (usize, usize)| {
        let (start, glyphs) = &old[row.min(old.len() - 1)];
        let byte = glyphs.get(col.min(glyphs.len().saturating_sub(1))).map_or(*start, |glyph| glyph.start);
        let row = new.partition_point(|(start, _)| *start <= byte).saturating_sub(1);
        let col = new[row].1.partition_point(|glyph| glyph.start <= byte).saturating_sub(1);
        (row, col)
    };
    (cursor.row, cursor.col) = map((cursor.row, cursor.col));
    *anchor = anchor.map(map);
    map((top, 0)).0
}

type HistoryPosition = (usize, (usize, usize));

#[derive(Default)]
struct HistoryLayout {
    width: u16,
    rows: Vec<Line<'static>>,
    positions: Vec<(usize, usize)>,
    messages: Vec<Range<usize>>,
}

impl HistoryLayout {
    fn invalidate_from(&mut self, index: usize) {
        if let Some(range) = self.messages.get(index) {
            self.rows.truncate(range.start);
            self.positions.truncate(range.start);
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
            let body_width = text_width(&entry.role, width);
            let mut body = quote_rows(entry, body_width, comments, false, tool_markers.get(&entry.id).map_or(&[], Vec::as_slice));
            if entry.text.is_empty() && !entry.attachments.is_empty() { body.clear(); }
            let (mut positions, mut lines): (Vec<_>, Vec<_>) = body.into_iter().map(|(offset, line)| ((0, offset), line)).unzip();
            for (index, attachment) in entry.attachments.iter().enumerate() {
                let label = format!("[画像: {}]", attachment.name);
                for (offset, glyphs) in wrap_glyphs_by(&label, body_width, |range| Span::raw(&label[range.clone()]).width()) {
                    positions.push((index + 1, offset));
                    let text = glyphs.into_iter().map(|range| &label[range]).collect::<String>();
                    lines.push(Line::styled(text, Style::default().fg(Color::Cyan)));
                }
            }
            let block_width = lines.iter().map(Line::width).max().unwrap_or(0);
            let mut positions = positions.into_iter();
            for line in place_message(lines, &entry.role, width, block_width).lines {
                self.positions.push(positions.next().unwrap_or((entry.attachments.len() + 1, 0)));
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
            self.positions.push((entry.attachments.len() + 2, 0));
        }
    }

    fn position_at(&self, row: usize) -> Option<HistoryPosition> {
        let index = self.messages.partition_point(|range| range.start <= row).checked_sub(1)?;
        Some((index, *self.positions.get(row)?))
    }

    fn row_at(&self, (index, position): HistoryPosition) -> Option<usize> {
        let range = self.messages.get(index)?;
        // 表や引用ラベルは複数行に展開されるため、同じ位置なら最初の行を選ぶ。
        let mut best = None;
        for row in range.start..=range.end {
            let candidate = self.positions[row];
            if candidate <= position && best.is_none_or(|(prev, _)| prev < candidate) { best = Some((candidate, row)); }
        }
        Some(best.map_or(range.start, |(_, row)| row))
    }

    fn rows(&self) -> &[Line<'static>] {
        &self.rows[..self.rows.len().saturating_sub(1)]
    }
}

#[test]
fn history_resize_keeps_the_source_position_inside_a_long_message() {
    let messages = [
        Message { id: 0, role: Role::Agent, text: "先の発言".into(), attachments: Vec::new() },
        Message { id: 1, role: Role::Agent, text: "abcdefghijKLMNOP\n締め".into(), attachments: Vec::new() },
    ];
    let mut layout = HistoryLayout::default();
    layout.update(&messages, 12, &[], &BTreeMap::new());
    let row = layout.messages[1].start + 1;
    assert_eq!(layout.rows()[row].to_string(), "▋ KLMNOP");
    let position = layout.position_at(row).unwrap();
    layout.update(&messages, 6, &[], &BTreeMap::new());
    assert_eq!(layout.rows()[layout.row_at(position).unwrap()].to_string(), "▋ ijKL");
    layout.update(&messages, 12, &[], &BTreeMap::new());
    assert_eq!(layout.row_at(position), Some(row));
}

#[test]
fn detail_resize_keeps_unicode_selection_and_the_scrolled_source_line() {
    let mut cursor = BodyCursor { row: 0, col: 3 };
    let mut anchor = Some((1, 1));
    let text = "ab日本cd\n\n終わり";
    let top = reflow_detail(text, 6, 4, 2, &mut cursor, &mut anchor);
    assert_eq!(top, 2);
    assert_eq!((cursor.row, cursor.col), (1, 0));
    assert_eq!(anchor, Some((1, 2)));
    assert_eq!(&text[selected_range(text, 4, anchor.unwrap(), (cursor.row, cursor.col)).unwrap()], "本cd");
}

#[test]
fn history_layout_reuses_rows_and_rebuilds_after_changes() {
    let mut messages = vec![
        Message { attachments: Vec::new(), id: 0, role: Role::Agent, text: "**first**".into() },
        Message { attachments: Vec::new(), id: 1, role: Role::Agent, text: "last".into() },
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
    assert_eq!(layout.rows()[3].to_string(), "▋ more");
    let comments = [Comment { quote: Quote { message_id: 0, byte_range: 2..7 }, text: "確認".into() }];
    layout.invalidate_from(0);
    layout.update(&messages, 20, &comments, &BTreeMap::new());
    assert_eq!(layout.rows()[0].to_string(), "▋ #1");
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
    quote_rows(entry, width, comments, show_source, tool_markers).into_iter().map(|(_, line)| line).collect()
}

fn quote_rows<'a>(entry: &'a Message, width: usize, comments: &[Comment], show_source: bool, tool_markers: &[usize]) -> Vec<(usize, Line<'a>)> {
    let mut ranges: Vec<_> = comments.iter().enumerate()
        .filter(|(_, comment)| comment.quote.message_id == entry.id)
        .map(|(index, comment)| (index + 1, &comment.quote.byte_range, false))
        .collect();
    let highlight = Style::default().bg(QUOTE_BG);
    let markup = match entry.role {
        Role::Agent if !show_source => crate::markdown::markup_at_width(&entry.text, width),
        Role::Agent => crate::markdown::markup(&entry.text),
        Role::User if entry.text.contains(['.', '/', ']']) => crate::markdown::markup(&entry.text).only_images(),
        Role::User => crate::markdown::Markup::default(),
    };
    let symbol = |range: &Range<usize>| if show_source { (&entry.text[range.clone()]).into() } else { markup.symbol(&entry.text, range) };
    let mut lines = Vec::new();

    for (row_start, glyphs) in wrap_glyphs_by(&entry.text, width, |range| {
        if markup.table_row(range.start).is_some() { 0 } else { Span::raw(symbol(range)).width() }
    }) {
        if !show_source && tool_markers.binary_search(&row_start).is_ok() {
            lines.push((row_start, Line::styled(&"..."[..width.min(3)], Style::default().add_modifier(Modifier::DIM))));
            continue;
        }
        let mut render = |parts: Vec<(Option<Range<usize>>, Span<'a>)>, empty_row| {
            let offset = parts.iter().filter_map(|(source, _)| source.as_ref().map(|range| range.start)).min().unwrap_or(row_start);
            let mut labels = Vec::new();
            let spans: Vec<_> = parts.into_iter().filter_map(|(source, mut span)| {
                if let Some(glyph) = source {
                    for (number, range, seen) in &mut ranges {
                        if glyph.start < range.end && range.start < glyph.end {
                            span.style = span.style.patch(highlight);
                            if !*seen {
                                labels.push(*number);
                                *seen = true;
                            }
                        }
                    }
                }
                (!span.content.is_empty()).then_some(span)
            }).collect();
            if !labels.is_empty() {
                // 番号を別の行に置き、複数の引用が同じ行にあっても本文の折り返しを変えない。
                let label = labels.iter().map(|number| format!("#{number}")).collect::<Vec<_>>().join(" ");
                lines.extend(wrap_lines(&label, width).into_iter().map(|line| (offset, Line::raw(line))));
            }
            if empty_row || !spans.is_empty() {
                lines.push((offset, Line::from(spans)));
            }
        };
        if let Some(table) = markup.table_row(row_start) {
            for line in &table.lines { render(line.clone(), false); }
        } else {
            let empty_row = glyphs.is_empty();
            render(glyphs.into_iter().map(|glyph| {
                let span = Span::styled(symbol(&glyph), markup.style_at(glyph.start));
                (Some(glyph), span)
            }).collect(), empty_row);
        }
    }
    lines
}

#[test]
fn local_images_display_names_without_changing_source_or_accepting_urls() {
    let text = "**本文** ![画面](screens/画面.png) [図](<screens/My Plot.JPG>)\n`![例](example.png)` ![外部](https://example.org/private.png)";
    let markup = crate::markdown::markup(text);
    assert_eq!(markup.links.iter().filter(|link| link.image).map(|link| &text[link.target.clone()]).collect::<Vec<_>>(),
        ["screens/画面.png", "screens/My Plot.JPG", "https://example.org/private.png"]);
    for (role, expected) in [(Role::Agent, "本文 [画像: 画面.png] [画像: My Plot.JPG]"),
        (Role::User, "**本文** [画像: 画面.png] [画像: My Plot.JPG]")]
    {
        let entry = Message { attachments: Vec::new(), id: 0, role, text: text.into() };
        assert_eq!(quote_lines(&entry, 100, &[], false, &[])[0].to_string(), expected);
        assert_eq!(quote_lines(&entry, 100, &[], true, &[])[0].to_string(), text.lines().next().unwrap());
    }
}

#[test]
fn markdown_history_hides_markers_but_details_keep_source() {
    let text = "## 見出し\n- **太字** と [リンク](https://example.org)\n- [x] 完了\n> 引用\n```rust\nlet n = 42;\n```";
    let entry = Message { attachments: Vec::new(), id: 0, role: Role::Agent, text: text.into() };
    let render = |source| quote_lines(&entry, 80, &[], source, &[]).iter().map(Line::to_string).collect::<Vec<_>>();
    assert_eq!(render(false), ["見出し", "• 太字 と リンク", "☑ 完了", "│ 引用", "▸ rust", "let n = 42;"]);
    assert_eq!(render(true), text.lines().collect::<Vec<_>>());
    let narrow = quote_lines(&entry, 9, &[], false, &[]);
    assert!(narrow.iter().all(|line| line.width() <= 9));
}

#[test]
fn tool_marker_is_dim_and_only_in_the_history_view() {
    let entry = Message { attachments: Vec::new(), id: 0, role: Role::Agent, text: "前\n\n後".into() };
    let marker = ["前\n".len()];
    let preview = quote_lines(&entry, 3, &[], false, &marker);
    assert_eq!(preview[1].to_string(), "...");
    assert!(preview[1].style.add_modifier.contains(Modifier::DIM));
    let mut layout = HistoryLayout::default();
    layout.update(std::slice::from_ref(&entry), 8, &[], &BTreeMap::from([(0, marker.to_vec())]));
    assert_eq!(layout.rows()[1].to_string(), "▋ ...");
    assert!(layout.rows()[1].style.add_modifier.contains(Modifier::DIM));
    assert_eq!(quote_lines(&entry, 3, &[], true, &marker)[1].to_string(), "");
    assert_eq!(entry.text, "前\n\n後");
}

#[test]
fn markdown_tables_align_wide_text_and_keep_raw_quotes() {
    let entry = Message { id: 1, role: Role::Agent, attachments: Vec::new(), text:
        "| 名前 | 件数 |\n| --- | ---: |\n| **A** | 3 |\n| 画面 | 20 |".into() };
    let rows = quote_lines(&entry, 30, &[], false, &[]);
    assert_eq!(rows.iter().map(Line::to_string).collect::<Vec<_>>(), [
        "┌──────┬──────┐", "│ 名前 │ 件数 │", "├──────┼──────┤",
        "│ A    │    3 │", "├──────┼──────┤", "│ 画面 │   20 │", "└──────┴──────┘",
    ]);
    assert!(rows[1].spans.iter().filter(|span| span.content.chars().any(char::is_alphanumeric))
        .all(|span| span.style.add_modifier.contains(Modifier::BOLD)));
    assert_eq!(quote_lines(&entry, 30, &[], true, &[])[2].to_string(), "| **A** | 3 |");
    assert!(quote_lines(&entry, 10, &[], false, &[])[0].to_string().starts_with('┌'));
}

#[test]
fn markdown_tables_wrap_long_cells_without_losing_markup_or_quotes() {
    let text = "| 項目 | 残っていること |\n| --- | --- |\n| `prop-review` | 長い説明があります。**確認事項**も保持します。 |\n| 分岐 | 元の会話に戻ります。 |";
    let entry = Message { id: 0, role: Role::Agent, attachments: Vec::new(), text: text.into() };
    let start = text.find("確認事項").unwrap();
    let comments = [Comment { quote: Quote { message_id: 0, byte_range: start..start + "確認事項".len() }, text: "確認".into() }];
    let rows = quote_lines(&entry, 35, &comments, false, &[]);
    assert!(rows.len() > text.lines().count());
    let widths: Vec<_> = rows.iter().filter(|line| line.to_string().starts_with(['┌', '│', '├', '└'])).map(Line::width).collect();
    assert_eq!(widths.len(), rows.len() - 1);
    assert!(widths.iter().all(|&width| width == 35));
    let highlighted: String = rows.iter().flat_map(|line| &line.spans)
        .filter(|span| span.style.bg == Some(QUOTE_BG) && span.style.add_modifier.contains(Modifier::BOLD))
        .map(|span| span.content.as_ref()).collect();
    assert_eq!(highlighted, "確認事項");
    assert_eq!(quote_text(std::slice::from_ref(&entry), &comments[0].quote), Some("確認事項"));
}

#[test]
fn markdown_quote_keeps_original_bytes_after_wrapping() {
    let entry = Message { attachments: Vec::new(), id: 1, role: Role::Agent, text: "**太字** `x`".into() };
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
    let entry = Message { attachments: Vec::new(), id: 7, role: Role::Agent, text: "あいうえ".into() };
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

fn safe_sticky_text(text: &str) -> String {
    text.lines().map(terminal_text).collect::<Vec<_>>().join("\n")
}

#[test]
fn quote_draft_appends_without_replacing_unsent_text() {
    let mut input = Composer::default();
    input.paste("書きかけ");
    input.cursor = 0;
    append_quote_draft(&mut input, &format!("{}\n", sticky::quoted("一行目\n二行目")));
    assert_eq!(input.text, "書きかけ\n\n> 一行目\n> 二行目\n\n");
    assert_eq!(input.cursor, input.text.len());
}

fn append_quote_draft(input: &mut Composer, text: &str) {
    input.cursor = input.text.len();
    if !input.text.is_empty() && !input.text.ends_with("\n\n") {
        if !input.text.ends_with('\n') { input.paste("\n"); }
        input.paste("\n");
    }
    input.paste(text);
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
    let messages = [Message { attachments: Vec::new(), id: 7, role: Role::Agent, text: "あい\nうえ".into() }];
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
            attachments: Vec::new(),
            id: 0,
            role: Role::User,
            text: "会話の表示を試したい。".into(),
        },
        Message {
            attachments: Vec::new(),
            id: 1,
            role: Role::Agent,
            text: "まずは短い発言で、左右の配置を確認しましょう。".into(),
        },
        Message {
            attachments: Vec::new(),
            id: 2,
            role: Role::User,
            text: "次は狭い端末でも試したいので、改行を入れない長い発言を用意してください。画面の右端でどこまで見えるのか、発言を開いたときに続きへ移動できるのか、端末の幅を変えるとどう見え方が変わるのかを確認したいです。".into(),
        },
        Message {
            attachments: Vec::new(),
            id: 3,
            role: Role::Agent,
            text: "まず、この長い発言を選んで開いてみてください。\n\n短い行。\n次は少し長い行です。短い行と長い行を上下に移動すると、カーソルの列がどう変わるかを確認できます。\n最後の行には日本語と英語を混ぜます：東京 / Tokyo / １２３ / abc".into(),
        },
        Message {
            attachments: Vec::new(),
            id: 4,
            role: Role::User,
            text: "コードが含まれる返答も見たい。\nRustの短い例を出して。".into(),
        },
        Message {
            attachments: Vec::new(),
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
            attachments: Vec::new(),
            id: 6,
            role: Role::User,
            text: "最後に、日本語と絵文字が混ざった行でカーソルを動かしたい。".into(),
        },
        Message {
            attachments: Vec::new(),
            id: 7,
            role: Role::Agent,
            text: "日本語：こんにちは、世界。\n絵文字：猫🐈と犬🐕、開発者👩‍💻、旗🇯🇵。\n結合文字：cafe\u{301} と café は似て見えます。\n\n以上です。".into(),
        },
    ]
}

#[derive(Clone, Default)]
struct Composer {
    text: String,
    cursor: usize,
    preferred_column: Option<u16>,
    top: usize,
}

fn editing_composer(input: &Composer, attachments: &[Attachment], editing: bool) -> bool {
    editing || !input.text.is_empty() || !attachments.is_empty()
}

fn recover_draft(messages: &mut [Message], failed: &mut Option<usize>, input: &mut Composer, attachments: &mut Vec<Attachment>) {
    if let Some(entry) = failed.take().and_then(|index| messages.get_mut(index)) {
        *input = Composer { text: entry.text.clone(), cursor: entry.text.len(), ..Composer::default() };
        *attachments = std::mem::take(&mut entry.attachments);
    }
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

enum EditMode {
    Normal,
    Insert,
    Command(String),
}

#[derive(Debug, PartialEq, Eq)]
enum DraftExit {
    Apply,
    Discard,
}

struct DraftEditor {
    buffer: Composer,
    mode: EditMode,
    delete_pending: bool,
    width: u16,
}

impl DraftEditor {
    fn new(input: &Composer) -> Self {
        Self { buffer: input.clone(), mode: EditMode::Normal, delete_pending: false, width: 0 }
    }

    fn line_bounds(&self) -> (usize, usize) {
        let cursor = self.buffer.cursor;
        let start = self.buffer.text[..cursor].rfind('\n').map_or(0, |at| at + 1);
        let end = self.buffer.text[cursor..].find('\n').map_or(self.buffer.text.len(), |at| cursor + at);
        (start, end)
    }

    fn move_cursor(&mut self, code: KeyCode) {
        self.buffer.edit(code.into(), self.width);
    }

    fn clamp_normal_cursor(&mut self) {
        let (start, end) = self.line_bounds();
        if start < end && self.buffer.cursor == end {
            let preferred = self.buffer.preferred_column;
            self.move_cursor(KeyCode::Left);
            self.buffer.preferred_column = preferred;
        }
    }

    fn key(&mut self, key: KeyEvent) -> Option<DraftExit> {
        match &mut self.mode {
            EditMode::Insert => {
                if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                    if self.buffer.cursor > self.line_bounds().0 { self.move_cursor(KeyCode::Left); }
                    self.mode = EditMode::Normal;
                } else if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    self.buffer.paste("\n");
                } else {
                    self.buffer.edit(key, self.width);
                }
            }
            EditMode::Command(command) => match (key.code, key.modifiers) {
                (KeyCode::Esc, KeyModifiers::NONE) => self.mode = EditMode::Normal,
                (KeyCode::Backspace, KeyModifiers::NONE) => { command.pop(); }
                (KeyCode::Enter, KeyModifiers::NONE) if key.kind == KeyEventKind::Press => match command.as_str() {
                    "wq" => return Some(DraftExit::Apply),
                    "q!" => return Some(DraftExit::Discard),
                    _ => {}
                },
                (KeyCode::Char(ch), modifiers) if command.len() < 16 && ch.is_ascii_graphic()
                    && !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) => command.push(ch),
                _ => {}
            },
            EditMode::Normal => {
                let delete_pending = std::mem::take(&mut self.delete_pending);
                let (start, end) = self.line_bounds();
                match (key.code, key.modifiers) {
                    (KeyCode::Char('h'), KeyModifiers::NONE) if self.buffer.cursor > start => self.move_cursor(KeyCode::Left),
                    (KeyCode::Char('l'), KeyModifiers::NONE) if self.buffer.cursor < end => self.move_cursor(KeyCode::Right),
                    (KeyCode::Char('j'), KeyModifiers::NONE) => self.move_cursor(KeyCode::Down),
                    (KeyCode::Char('k'), KeyModifiers::NONE) => self.move_cursor(KeyCode::Up),
                    (KeyCode::Char('0'), KeyModifiers::NONE) => self.move_cursor(KeyCode::Home),
                    (KeyCode::Char('$'), KeyModifiers::NONE | KeyModifiers::SHIFT) => self.move_cursor(KeyCode::End),
                    (KeyCode::Char('i' | 'a'), KeyModifiers::NONE) => {
                        if key.code == KeyCode::Char('a') && self.buffer.cursor < end { self.move_cursor(KeyCode::Right); }
                        self.mode = EditMode::Insert;
                    }
                    (KeyCode::Char('x'), KeyModifiers::NONE) if self.buffer.cursor < end => self.move_cursor(KeyCode::Delete),
                    (KeyCode::Char('d'), KeyModifiers::NONE) if delete_pending && key.kind == KeyEventKind::Press => {
                        let removed = if end < self.buffer.text.len() { start..end + 1 } else { start.saturating_sub(1)..end };
                        self.buffer.cursor = removed.start;
                        self.buffer.text.drain(removed);
                        self.move_cursor(KeyCode::Home);
                    }
                    (KeyCode::Char('d'), KeyModifiers::NONE) if key.kind == KeyEventKind::Press => self.delete_pending = true,
                    (KeyCode::Char(':'), KeyModifiers::NONE | KeyModifiers::SHIFT) => self.mode = EditMode::Command(String::new()),
                    _ => {}
                }
                if matches!(self.mode, EditMode::Normal) { self.clamp_normal_cursor(); }
            }
        }
        None
    }

    fn render(&mut self, frame: &mut ratatui::Frame<'_>) {
        let screen = frame.area();
        let width = (screen.width - screen.width / 8).min(100);
        let height = screen.height - screen.height / 4;
        let popup = Rect::new(screen.x + (screen.width - width) / 2, screen.y + (screen.height - height) / 2, width, height);
        let block = Block::bordered().title(" 下書き編集 ");
        let inner = block.inner(popup);
        let [body, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
        self.width = body.width;
        frame.render_widget(Clear, popup);
        frame.render_widget(block, popup);

        if matches!(self.mode, EditMode::Normal) { self.clamp_normal_cursor(); }
        let rows = self.buffer.rows(self.width);
        let (row, column) = self.buffer.position(&rows);
        let visible = usize::from(body.height);
        let top = &mut self.buffer.top;
        *top = (*top).min(row).max((row + 1).saturating_sub(visible));
        let lines: Vec<_> = rows.iter().skip(*top).take(visible)
            .map(|row| Line::raw(&self.buffer.text[row.text.clone()])).collect();
        frame.render_widget(Paragraph::new(lines), body);
        let status = match &self.mode {
            EditMode::Normal if self.delete_pending => "NORMAL  d…".into(),
            EditMode::Normal => "NORMAL  i/a: 挿入  :wq: 反映  :q!: 破棄".into(),
            EditMode::Insert => "INSERT  Esc: ノーマル".into(),
            EditMode::Command(command) => format!(":{command}"),
        };
        if matches!(self.mode, EditMode::Command(_)) {
            if !footer.is_empty() {
                frame.set_cursor_position((footer.x + (status.len() as u16).min(footer.width - 1), footer.y));
            }
        } else if !body.is_empty() {
            frame.set_cursor_position((body.x + column.min(body.width - 1), body.y + (row - *top) as u16));
        }
        frame.render_widget(Paragraph::new(status).style(Style::default().fg(Color::Cyan)), footer);
    }
}

#[test]
fn draft_editor_handles_graphemes_lines_and_local_exit_commands() {
    let input = Composer { text: "あ👩‍💻b\n二行目\n最後".into(), ..Composer::default() };
    let mut editor = DraftEditor::new(&input);
    editor.width = 40;
    let type_keys = |editor: &mut DraftEditor, text: &str| {
        for ch in text.chars() { assert_eq!(editor.key(KeyCode::Char(ch).into()), None); }
    };
    type_keys(&mut editor, "lxjddk$a!");
    assert_eq!(editor.key(KeyCode::Enter.into()), None);
    type_keys(&mut editor, "新");
    editor.key(KeyCode::Esc.into());
    type_keys(&mut editor, ":wq");
    assert_eq!(editor.key(KeyCode::Enter.into()), Some(DraftExit::Apply));
    assert_eq!(editor.buffer.text, "あb!\n新\n最後");
    assert_eq!(input.text, "あ👩‍💻b\n二行目\n最後");

    let mut editor = DraftEditor::new(&input);
    type_keys(&mut editor, "x:q!");
    assert_eq!(editor.key(KeyCode::Enter.into()), Some(DraftExit::Discard));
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
    Models,
    Note,
    Git,
    Spec,
    Review,
}

enum SpecUpdate {
    Review(io::Result<crate::ael::Review>),
    Anchor(usize, io::Result<Option<crate::ael::Location>>),
}

#[derive(Default)]
struct SpecView {
    review: Option<crate::ael::Review>,
    selected: usize,
    detail: bool,
    detail_top: usize,
    message: Option<String>,
    job: Option<mpsc::Receiver<SpecUpdate>>,
    preferred_entity: Option<String>,
}

impl SpecView {
    fn start(&mut self, task: impl FnOnce() -> SpecUpdate + Send + 'static) {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || { let _ = sender.send(task()); });
        self.job = Some(receiver);
    }

    fn refresh(&mut self) {
        if self.job.is_some() { return; }
        self.review = None;
        self.message = None;
        self.selected = 0;
        self.detail = false;
        self.detail_top = 0;
        self.start(|| SpecUpdate::Review(crate::ael::Review::load()));
    }

    fn report(&self) -> Option<&crate::ael::Report> {
        match &self.review { Some(crate::ael::Review::Report(report)) => Some(report), _ => None }
    }

    fn poll(&mut self) {
        let Some(result) = self.job.as_ref().map(mpsc::Receiver::try_recv) else { return; };
        self.message = match result {
            Ok(SpecUpdate::Review(result)) => match result {
                Ok(review) => {
                    self.review = Some(review);
                    if let Some(key) = self.preferred_entity.take()
                        && let Some(index) = self.report().and_then(|r| r.rows.iter().position(|row| row.entity.as_ref() == Some(&key)))
                    { self.selected = index; }
                    None
                }
                Err(err) => { self.preferred_entity = None; Some(format!("AEL 差分の取得に失敗: {err}")) }
            },
            Ok(SpecUpdate::Anchor(index, result)) => {
                let message = match result {
                    Ok(Some(location)) => {
                        if let Some(crate::ael::Review::Report(report)) = &mut self.review {
                            report.rows[index].location = Some(location);
                        }
                        None
                    }
                    Ok(None) => Some("この仕様に開けるコード位置はありません".into()),
                    Err(err) => Some(format!("コード位置の取得に失敗: {err}")),
                };
                if self.selected == index { message } else { self.message.take() }
            }
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Some("AEL の処理が中断されました".into()),
        };
        self.job = None;
    }

    fn navigate(&mut self, down: bool, step: usize) {
        let Some(report) = self.report() else { return; };
        let last = report.rows.len().saturating_sub(1);
        self.selected = if down { self.selected.saturating_add(step).min(last) } else { self.selected.saturating_sub(step) };
        self.detail = false;
        self.message = None;
    }

    fn toggle_detail(&mut self) {
        let Some(report) = self.report() else { return; };
        let Some(row) = report.rows.get(self.selected) else { return; };
        let target = row.entity.as_ref().filter(|_| row.location.is_none()).map(|key| (report.root.clone(), key.clone()));
        self.detail = !self.detail;
        self.detail_top = 0;
        self.message = None;
        if self.detail && self.job.is_none() && let Some((root, key)) = target {
            let index = self.selected;
            self.start(move || SpecUpdate::Anchor(index, crate::ael::anchor(&root, &key)));
        }
    }

    fn page(&mut self, down: bool) {
        if self.detail {
            self.detail_top = if down { self.detail_top.saturating_add(4) } else { self.detail_top.saturating_sub(4) };
        } else { self.navigate(down, 10); }
    }

    fn render(&mut self, frame: &mut ratatui::Frame, area: Rect, focus: Style) {
        let block = workspace_panel("仕様差分 · AEL · Esc 戻る");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let (height, width) = (usize::from(inner.height), usize::from(inner.width).max(1));
        if height == 0 { return; }
        let help = if self.report().is_none_or(|report| report.rows.is_empty()) {
            "r 更新"
        } else if self.detail {
            "PgUp/PgDn 詳細 · g コード · q 質問 · r 更新"
        } else { "j/k 選択 · Enter 詳細 · g コード · q 質問 · r 更新" };
        let mut lines: Vec<_> = panel_lines(help, width).map(|line| line.style(Style::default().fg(Color::Cyan))).collect();
        if let Some(report) = self.report() {
            lines.extend(panel_lines(&format!("基準 {} → 作業ツリー", report.base.chars().take(12).collect::<String>()), width));
            lines.extend(panel_lines(&terminal_text(&report.check), width));
            if report.rows.is_empty() {
                lines.push(Line::styled("仕様差分・診断なし", Style::default().add_modifier(Modifier::DIM)));
            } else if height > lines.len() + 4 {
                section_heading(&mut lines, width, Color::Magenta, &format!("変更・診断 · {} 件", report.rows.len()));
            }
            let mut details = Vec::new();
            if self.detail && let Some(row) = report.rows.get(self.selected) {
                if let Some(note) = &self.message { details.extend(panel_lines(note, width)); }
                else if self.job.is_some() { details.push(Line::raw("コード位置を取得中…")); }
                if let Some(location) = &row.location { details.push(Line::raw(format!("g: {}", location.label()))); }
                if let Some(key) = &row.entity { details.push(Line::raw(key.clone())); }
                details.extend(panel_lines(&row.detail, width));
            }
            let room = height.saturating_sub(lines.len());
            let detail_height = details.len().min(room / 2);
            let divider = detail_height > 0 && room >= 4;
            let list_height = room - detail_height - usize::from(divider);
            let top = self.selected.saturating_sub(list_height.saturating_sub(1));
            lines.extend(report.rows.iter().enumerate().skip(top).take(list_height).map(|(i, row)| {
                picker_row(Line::raw(row.title.clone()), i == self.selected, focus)
            }));
            if divider { lines.push(Line::styled("─".repeat(width), Style::default().fg(Color::DarkGray))); }
            self.detail_top = self.detail_top.min(details.len().saturating_sub(detail_height));
            lines.extend(details.into_iter().skip(self.detail_top).take(detail_height));
        } else if let Some(crate::ael::Review::Unsupported(note)) = &self.review {
            lines.extend(panel_lines(note, width));
        } else if let Some(note) = &self.message {
            lines.extend(panel_lines(note, width));
        } else {
            lines.push(Line::raw("AEL の差分を取得中…"));
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

fn screen_loop(
    terminal: &mut ratatui::DefaultTerminal,
    mut message: Vec<Message>,
    mut chat: Option<ChatConnection>,
) -> io::Result<bool> {
    let focus_style = terminal_focus_style();
    let mut rex_status = chat.is_some().then(ProgramStatus::new);
    let mut workspace_view = Workspace::Home;
    let mut workspace_only = false;
    let mut compact = false;
    let mut home_top: usize = 0;
    let mut skill_name = String::new();
    let mut skill_diagnostics: Option<String> = None;
    let mut skills = Vec::new();
    let mut skill_selected: usize = 0;
    let mut models = None::<ModelOptions>;
    let mut model_selected = 0usize;
    let mut model_error = None::<String>;
    let mut extra_top = 0usize;
    let mut git_text = String::new();
    let mut push_pending = false;
    let mut commit_job: Option<crate::fcom::Job> = None;
    let mut commit_state = CommitState::Planning;
    let mut commit_enter_at: Option<Instant> = None;
    let mut git_result = None;
    let mut editor_error: Option<String> = None;
    let mut current_session = chat.as_ref().map(|chat| chat.initial_session.clone()).unwrap_or_default();
    let mut new_provider = Provider::Fx;
    let mut provider = Provider::Fx;
    let mut sessions = Vec::<SessionRow>::new();
    let mut grouped_sessions = 0;
    let mut filter = SessionFilter::default();
    let mut confirm_origin = None::<Branch>;
    let mut origin_range = None::<Range<usize>>;
    let mut session_index: usize = 0;
    let mut session_error = None;
    let mut confirm_switch = false;
    let mut activity_top: usize = 0;
    let mut tools = Vec::new();
    let mut notices = VecDeque::new();
    let mut quit_keys = QuitKeys::default();
    let mut input = Composer::default();
    let mut attachments = Vec::<Attachment>::new();
    let mut attachment_index: usize = 0;
    let mut history_attachment = None::<(usize, usize)>;
    let mut failed_draft = None;
    let mut draft_editor = None::<DraftEditor>;
    let mut rex_editor = None::<crate::rex_edit::Job>;
    let mut leaf_job = None::<crate::rex_edit::Job<()>>;
    let mut note_job = None::<crate::rex_edit::Job<()>>;
    let mut composer_width = 0;
    let mut composing = chat.is_some();
    let mut busy = chat.is_some();
    let mut reply_index = None;
    let mut after_tool = false;
    let mut tool_markers = BTreeMap::<usize, Vec<usize>>::new();
    let mut turn_active = false;
    let mut prompt_cancel = None::<PromptCancel>;
    let mut cancelling = false;
    let mut cancelled = false;
    let mut writing = false;
    let mut separator_clock = Instant::now();
    let mut turn_tools = BTreeSet::new();
    let mut turn_message = 0;
    let mut follow_tail = true;
    let mut selected = 0;
    let mut top_row = 0;
    let mut reveal_selection = false;

    let mut opened: Option<usize> = None;

    let mut cursor = BodyCursor::default();

    let mut selection_anchor: Option<(usize, usize)> = None;

    let mut quote_preview: Option<Quote> = None;

    let mut comments: Vec<Comment> = Vec::new();
    let mut stickies = sticky::Book::default();
    let mut sticky_view = None::<sticky::View>;
    let mut comments_unsaved = false;
    let mut comments_write_blocked = false;
    let mut comments_top: usize = 0;
    let mut send_preview: Option<String> = None;
    let mut draft: Option<String> = None;

    let mut viewport_width = 0;
    let mut history_layout = HistoryLayout::default();
    let mut history_position: Option<(usize, HistoryPosition)> = None;
    let mut history_area = Rect::default();
    let mut right_area = Rect::default();
    let mut detail_top: Option<usize> = None;
    let mut detail_first_row = 0;
    let mut pending_event = None;
    let mut quota = crate::fx::PlanQuota::default();
    let mut quota_job = None::<mpsc::Receiver<crate::fx::PlanQuota>>;
    let mut quota_next = Instant::now();
    let mut spec = SpecView::default();
    let mut owners = crate::workflow::Assignments::default();
    let mut proposal_review = review::ReviewPane::default();
    let mut review_sending = false;

    loop {
        spec.poll();
        proposal_review.poll();
        if let Some(view) = &mut sticky_view && let Some(job) = &view.job {
            let result = match job.result.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(io::Error::other("質問の処理が終了しました"))),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                view.job = None;
                view.error = match result {
                    Ok(answer) => stickies.save(&current_session, &message, view.quote.clone(), &view.question, &answer)
                        .err().map(|err| format!("回答を保存できません: {err}")),
                    Err(err) => Some(format!("回答を取得できません: {err}")),
                };
                comments_top = 0;
            }
        }
        if let Some(result) = quota_job.as_ref().map(mpsc::Receiver::try_recv) {
            match result {
                Ok(value) => { quota = value; quota_job = None; }
                Err(mpsc::TryRecvError::Disconnected) => { quota = crate::fx::PlanQuota::default(); quota_job = None; }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(chat) = &mut chat {
            while busy {
                match chat.events.try_recv() {
                    Ok(ChatEvent::Text(text)) if !text.is_empty() => {
                        writing = true;
                        let index = *reply_index.get_or_insert_with(|| {
                            let id = message.len();
                            message.push(Message { attachments: Vec::new(), id, role: Role::Agent, text: String::new() });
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
                    Ok(ChatEvent::Image(image)) => {
                        writing = true;
                        let index = *reply_index.get_or_insert_with(|| {
                            let id = message.len();
                            message.push(Message { attachments: Vec::new(), id, role: Role::Agent, text: String::new() });
                            if follow_tail { selected = id; }
                            id
                        });
                        if let Err(err) = crate::fx::append_image(&mut message[index].attachments, &image) {
                            message[index].text.push_str(&format!("\n[画像を表示できません: {err}]"));
                        }
                        history_layout.invalidate_from(index);
                    }
                    Ok(ChatEvent::Tool(tool)) => {
                        after_tool |= tool.starts_call;
                        if tool.starts_call {
                            writing = false;
                        }
                        turn_tools.insert(tool.id.clone());
                        record_tool(&mut tools, tool);
                    }
                    Ok(ChatEvent::Notice(notice)) => {
                        if notices.len() == 20 {
                            notices.pop_front();
                        }
                        notices.push_back(notice);
                    }
                    Ok(ChatEvent::Started(cancel)) => {
                        if let Some(status) = &mut rex_status { status.set(RexState::Working); }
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
                            if let Some(status) = &mut rex_status { status.set(RexState::Permission); }
                            let ControlFlow::Continue(choice) = confirm_permission(terminal, &request, &mut quit_keys)? else {
                                return Ok(busy);
                            };
                            if choice.is_some() && let Some(status) = &mut rex_status { status.set(RexState::Working); }
                            choice
                        };
                        cancelling |= choice.is_none();
                        answer.send(choice).map_err(io::Error::other)?;
                    }
                    Ok(ChatEvent::Sessions(result)) => {
                        busy = false;
                        match result {
                            Ok((entries, grouped)) => {
                                grouped_sessions = grouped;
                                if grouped > 0 {
                                    session_index = entries.iter().position(|row| row.entry.id == current_session).map_or(0, |i| i + 1);
                                }
                                sessions = entries;
                            }
                            Err(err) => session_error = Some(terminal_text(&err)),
                        }
                    }
                    Ok(ChatEvent::ForkTab(result)) => {
                        busy = false;
                        editor_error = Some(terminal_text(&result.err().unwrap_or_else(|| "分岐先を Rex の別タブで開きました".into())));
                    }
                    Ok(ChatEvent::ModelChanged(result)) => {
                        busy = false;
                        match result {
                            Ok(options) => {
                                model_selected = options.choices.iter().position(|id| *id == options.current).unwrap_or(0);
                                models = Some(options);
                                model_error = None;
                            }
                            Err(err) => model_error = Some(terminal_text(&err)),
                        }
                    }
                    Ok(ChatEvent::Switched(result, intent)) => {
                        busy = false;
                        match result {
                            Ok((id, history, caps)) => {
                                chat.capabilities = caps;
                                notices.clear();
                                if let Some(status) = &mut rex_status { status.set(RexState::Idle); }
                                provider = Provider::split(&id)?.0;
                                current_session = id;
                                if !matches!(intent, SessionSwitch::Handoff) {
                                    proposal_review = review::ReviewPane::default();
                                }
                                models = history.model;
                                model_error = None;
                                tool_markers.clear();
                                message = history.messages.into_iter().enumerate().map(|(id, item)| {
                                    if !item.markers.is_empty() { tool_markers.insert(id, item.markers); }
                                    Message { attachments: item.attachments, id, role: item.role, text: item.text }
                                }).collect();
                                selected = message.len().saturating_sub(1);
                                top_row = 0;
                                follow_tail = true;
                                reveal_selection = false;
                                opened = None;
                                selection_anchor = None;
                                quote_preview = None;
                                comments.clear();
                                stickies = sticky::Book::load(&current_session, &message);
                                comments_unsaved = false;
                                comments_write_blocked = false;
                                match saved_path(&current_session, "json")
                                    .and_then(|path| restore_comments(&path, &message))
                                {
                                    Ok((saved, omitted)) => {
                                        comments = saved;
                                        if omitted > 0 {
                                            comments_write_blocked = true;
                                            editor_error = Some(format!("引用を特定できないコメントが{omitted}件あります。元の保存ファイルは上書きしません"));
                                        }
                                    }
                                    Err(err) => {
                                        comments_write_blocked = true;
                                        editor_error = Some(format!("コメントの読み込み: {err}"));
                                    }
                                }
                                history_layout.invalidate_from(0);
                                history_position = None;
                                detail_top = None;
                                comments_top = 0;
                                tools.clear();
                                for tool in history.tools { record_tool(&mut tools, tool); }
                                draft = None;
                                input = Composer::default();
                                attachments.clear();
                                attachment_index = 0;
                                history_attachment = None;
                                failed_draft = None;
                                composing = true;
                                origin_range = None;
                                match intent {
                                    SessionSwitch::Origin(branch) => {
                                        composing = false;
                                        if let Some((index, range)) = branch.locate(&message) {
                                            selected = index;
                                            opened = Some(index);
                                            follow_tail = false;
                                            origin_range = (!range.is_empty()).then_some(range);
                                        } else {
                                            editor_error = Some("親チャットを開きましたが、分岐元の発言を特定できません".into());
                                        }
                                    }
                                    SessionSwitch::Handoff => {
                                        proposal_review.retarget(&current_session);
                                        composing = false;
                                        workspace_view = Workspace::Review;
                                        cancelled = false;
                                        continue;
                                    }
                                    SessionSwitch::Peer(turn) => {
                                        if let Some((index, _)) = message
                                            .iter()
                                            .enumerate()
                                            .filter(|(_, m)| m.role == Role::User)
                                            .nth(turn.saturating_sub(1))
                                        {
                                            match review::ReviewPane::from_turn(&current_session, &message, index) {
                                                Ok(pane) => {
                                                    proposal_review = pane;
                                                    selected = index;
                                                    follow_tail = false;
                                                    reveal_selection = true;
                                                    composing = false;
                                                    workspace_view = Workspace::Review;
                                                    cancelled = false;
                                                    continue;
                                                }
                                                Err(err) => editor_error = Some(err.to_string()),
                                            }
                                        } else {
                                            editor_error = Some("引き継ぎ先の発言を特定できません".into());
                                        }
                                    }
                                    SessionSwitch::Ordinary => {}
                                }
                                cancelled = false;
                                workspace_only = false;
                                workspace_view = Workspace::Home;
                            }
                            Err(err) => {
                                if matches!(intent, SessionSwitch::Handoff) {
                                    proposal_review.failed(&err);
                                } else if workspace_view == Workspace::Sessions {
                                    session_error = Some(terminal_text(&err));
                                } else {
                                    editor_error = Some(terminal_text(&err));
                                }
                            }
                        }
                    }
                    Ok(ChatEvent::Done(result, diff)) => {
                        if let Some(status) = &mut rex_status {
                            status.set(match &result {
                                Ok(false) => RexState::Done,
                                Ok(true) => RexState::Idle,
                                Err(_) => RexState::Error,
                            });
                        }
                        busy = false;
                        turn_active = false;
                        prompt_cancel = None;
                        cancelling = false;
                        writing = false;
                        let completed_tools = std::mem::take(&mut turn_tools);
                        reply_index = None;
                        after_tool = false;
                        if std::mem::take(&mut review_sending) {
                            match result {
                                Ok(was_cancelled) => {
                                    cancelled = was_cancelled;
                                    let log = tools
                                        .iter()
                                        .filter(|tool| completed_tools.contains(&tool.id))
                                        .map(|tool| {
                                            format!(
                                                "{} · {}",
                                                tool.status.as_deref().unwrap_or("状態不明"),
                                                tool_label(tool, true)
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    let record = review::TurnRecord {
                                        cancelled: was_cancelled,
                                        diff,
                                        log,
                                    };
                                    editor_error = Some(
                                        match proposal_review.link_turn(
                                            &current_session,
                                            &message,
                                            turn_message,
                                            record,
                                        ) {
                                            Ok(()) if was_cancelled => "中止 · R で途中の差分を確認".into(),
                                            Ok(()) => "提案を紐づけました · R で確認".into(),
                                            Err(err) => format!("提案は未紐づけ: {}", terminal_text(&err.to_string())),
                                        },
                                    );
                                    proposal_review = review::ReviewPane::default();
                                }
                                Err(err) => {
                                    if diff.is_none() && message.len() == turn_message + 1 {
                                        message.pop();
                                        selected = message.len().saturating_sub(1);
                                        history_layout.invalidate_from(turn_message);
                                    }
                                    // 通常の入力欄に復元すると、版の再確認なしで再送できてしまう。
                                    proposal_review.failed(&err.to_string());
                                    editor_error = Some(format!("送信: {err} · r で依頼を再確認"));
                                }
                            }
                            continue;
                        }
                        match result {
                            Ok(was_cancelled) => cancelled = was_cancelled,
                            Err(err) => {
                                failed_draft = Some(turn_message);
                                if !editing_composer(&input, &attachments, draft_editor.is_some() || rex_editor.is_some()) {
                                    recover_draft(&mut message, &mut failed_draft, &mut input, &mut attachments);
                                    attachment_index = 0;
                                }
                                history_layout.invalidate_from(turn_message);
                                editor_error = Some(format!("送信: {err}"));
                            }
                        }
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

        let diagnostics = if workspace_view == Workspace::Activity && provider == Provider::Fx {
            chat.as_mut().map(|chat| {
                let text = chat.diagnostics.recent().unwrap_or_else(|err| format!("診断ログを読めません: {err}"));
                (chat.diagnostics.path.clone(), text)
            })
        } else {
            None
        };
        let note = (workspace_view == Workspace::Note).then(workspace::read_note);
        if let Some(job) = &rex_editor {
            let outcome = match job.result.try_recv() {
                Ok(outcome) => Some(outcome),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(io::Error::other("Rex の編集処理が終了しました"))),
            };
            if let Some(outcome) = outcome {
                rex_editor = None;
                match outcome {
                    Ok(Some(text)) => {
                        input = Composer::default();
                        input.paste(&text);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        editor_error = Some(format!("Rex: {err}"));
                        draft_editor = Some(DraftEditor::new(&input));
                    }
                }
            }
        }
        if let Some(event) = leaf_job.as_ref().map(|job| job.result.try_recv()) {
            match event {
                Ok(result) => {
                    leaf_job = None;
                    if let Err(err) = result { editor_error = Some(format!("Leaf: {err}")); }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    leaf_job = None;
                    editor_error = Some("Leaf の表示処理が終了しました".into());
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(job) = &note_job {
            let outcome = match job.result.try_recv() {
                Ok(outcome) => Some(outcome),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(io::Error::other("Rex の編集処理が終了しました"))),
            };
            if let Some(outcome) = outcome {
                note_job = None;
                if let Err(err) = outcome { editor_error = Some(format!("Note: {err}")); }
            }
        }
        let editing_draft = draft_editor.is_some() || rex_editor.is_some();
        let filtered = !filter.query.is_empty();
        let visible_sessions = if workspace_view == Workspace::Sessions {
            filter.visible(&sessions)
        } else { Vec::new() };
        let first = usize::from(filtered);
        let last = visible_sessions.len().max(first);
        let selected_session = session_index.checked_sub(1).and_then(|i| visible_sessions.get(i)).copied();
        let mut render_screen = |frame: &mut ratatui::Frame<'_>| {
            compact = frame.area().width < SPLIT_MIN_WIDTH;
            if !compact { workspace_only = false; }
            let needs_workspace = send_preview.is_some() || draft.is_some() || sticky_view.is_some() || push_pending
                || commit_job.is_some() || matches!(workspace_view, Workspace::Skills | Workspace::Sessions | Workspace::Models | Workspace::Review);
            let [area, workspace] = pane_areas(frame.area(), workspace_only || needs_workspace);

            let area = area.inner(Margin::new(1, 0));
            let area = if !area.is_empty() && chat.is_some() {
                composer_width = area.width;
                let rows = input.rows(composer_width);
                let (row, column) = input.position(&rows);
                let height = rows.len().min(usize::from((area.height / 2).clamp(1, 6)));
                input.top = input.top.min(rows.len() - height).min(row).max((row + 1).saturating_sub(height));
                let attachment_rows = attachments.len().min(usize::from((area.height / 4).max(1)));
                let [history, composer, attached, bottom] = Layout::vertical([
                    Constraint::Min(0),
                    Constraint::Length(height as u16),
                    Constraint::Length(attachment_rows as u16),
                    Constraint::Length(1),
                ])
                .areas(area);
                let preview: Vec<_> = rows.iter().skip(input.top).take(height).enumerate().map(|(index, row)| {
                    let prompt = Span::raw(if index == 0 { "❯ " } else { "  " });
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
                if !attached.is_empty() {
                    let visible = usize::from(attached.height);
                    let first = attachment_index.min(attachments.len().saturating_sub(visible));
                    let names: Vec<_> = attachments.iter().enumerate().skip(first).take(usize::from(attached.height))
                        .map(|(index, attachment)| {
                            let mark = if index == attachment_index { "›" } else { " " };
                            Line::styled(format!(" {mark} [画像: {}]", attachment.name), Style::default().fg(Color::Cyan))
                        }).collect();
                    frame.render_widget(Paragraph::new(names).style(style), attached);
                }
                if !bottom.is_empty() {
                    frame.render_widget(Line::styled("─".repeat(usize::from(bottom.width)), Style::default().fg(Color::White)), bottom);
                }
                if composing && !editing_draft && send_preview.is_none() && sticky_view.is_none() && workspace_view != Workspace::Sessions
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
            } else if rex_editor.is_some() {
                "Editing in Neovim".into()
            } else if cancelled {
                "Cancelled".into()
            } else {
                "Ready".into()
            };
            let animation = (turn_active && !cancelling && editor_error.is_none()).then(|| separator_clock.elapsed());
            if !status_area.is_empty() {
                frame.render_widget(chat_separator(&status, usize::from(status_area.width), animation), status_area);
            }

            let workspace = if !workspace.is_empty() && send_preview.is_none() && sticky_view.is_none() && draft.is_none() {
                let lines = workspace_navigation(workspace_view, compact, chat.is_some(), usize::from(workspace.width), focus_style);
                let height = (lines.len() as u16).min(workspace.height.saturating_sub(1));
                let [bar, body] = Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(workspace);
                frame.render_widget(Paragraph::new(lines), bar);
                body
            } else {
                workspace
            };

            history_area = area;
            right_area = workspace;
            if workspace.is_empty() {
                // 非表示のペインは描画せず、次に開いたときのスクロール位置を保つ。
            } else if workspace_view == Workspace::Home {
                let block = Block::default()
                    .borders(Borders::LEFT)
                    .border_style(Style::default().fg(Color::DarkGray))
                    .padding(Padding::new(1, 1, 1, 0));
                let inner = block.inner(workspace);
                let width = usize::from(inner.width).max(1);
                let mut lines = home_cards(width, chat.is_some(), quota.five_hours, quota.week);
                if let Some(chat) = &chat {
                    let model = models
                        .as_ref()
                        .map(|m| terminal_text(&m.current))
                        .unwrap_or_else(|| "既定".into());
                    if !chat.capabilities.quota {
                        lines.drain(..3.min(lines.len()));
                        let restriction = match provider {
                            Provider::Sakana => "単発 · 読取専用 · 再開不可",
                            Provider::Pi => "再開可 · ツール無効 · 分岐不可",
                            _ => "再開可 · 分岐不可",
                        };
                        lines.insert(0, Line::raw(restriction));
                    }
                    lines.insert(
                        0,
                        Line::styled(
                            format!("{} · {model}", provider.label()),
                            Style::default().fg(Color::Green),
                        ),
                    );
                }
                let height = usize::from(inner.height);
                home_top = home_top.min(lines.len().saturating_sub(height));
                let visible: Vec<_> = lines.into_iter().skip(home_top).take(height).collect();
                frame.render_widget(Paragraph::new(visible).block(block), workspace);
            } else if workspace_view == Workspace::Review {
                proposal_review.render(frame, workspace, focus_style);
            } else if workspace_view == Workspace::Spec {
                spec.render(frame, workspace, focus_style);
            } else if matches!(workspace_view, Workspace::Note | Workspace::Git) {
                let (title, text) = match &note {
                    Some(Ok(note)) if note.is_empty() => ("Note  ·  e 編集", format!("{NOTE_PATH}\n\nまだメモはありません。")),
                    Some(Ok(note)) => ("Note  ·  e 編集", note.clone()),
                    Some(Err(err)) => ("Note  ·  e 編集", format!("{NOTE_PATH}: {err}")),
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
                        ("Git  ·  m fcom  /  u push", text)
                    },
                };
                let reviewing_commit = commit_job.is_some() && matches!(commit_state, CommitState::Review(_));
                let block = workspace_panel(title);
                let block = if reviewing_commit { block.title_bottom(" Enter: 承認 / Esc: 取消 ") } else { block };
                let inner = block.inner(workspace);
                let height = usize::from(inner.height);
                commit_plan_visible = reviewing_commit && height > 0 && inner.width > 0;
                let width = usize::from(inner.width).max(1);
                let note_body;
                let lines = if matches!(&note, Some(Ok(value)) if !value.is_empty()) {
                    note_body = Message { id: 0, role: Role::Agent, text, attachments: Vec::new() };
                    quote_lines(&note_body, width, &[], false, &[])
                } else if note.is_none() && commit_job.is_none() && !push_pending && git_result.is_none() {
                    git_status_lines(&text, width)
                } else {
                    panel_lines(&text, width).collect()
                };
                extra_top = extra_top.min(lines.len().saturating_sub(height));
                let visible: Vec<_> = lines.into_iter().skip(extra_top).take(height).collect();
                frame.render_widget(Paragraph::new(visible).block(block), workspace);
            } else if workspace_view == Workspace::Models {
                let block = workspace_panel(format!("モデル · {} · Enter 切替 · Esc 戻る", provider.label()));
                let inner = block.inner(workspace);
                let width = usize::from(inner.width).max(1);
                let mut lines = Vec::new();
                if !chat.as_ref().is_some_and(|c| c.capabilities.models) {
                    lines.extend(panel_lines("モデルは接続先で設定してください", width));
                } else if let Some(options) = &models {
                    lines.extend(panel_lines(&format!("現在: {}", terminal_text(&options.current)), width)
                        .map(|line| line.style(Style::default().fg(Color::Green))));
                    if busy { lines.push(Line::raw("処理中はモデルを切り替えられません")); }
                    if let Some(err) = &model_error { lines.extend(panel_lines(err, width).map(|line| line.style(Style::default().fg(Color::Red)))); }
                    if usize::from(inner.height) > lines.len() + 3 {
                        section_heading(&mut lines, width, Color::Magenta, &format!("候補 · {} 件", options.choices.len()));
                    }
                    let room = usize::from(inner.height).saturating_sub(lines.len());
                    let top = model_selected.saturating_sub(room.saturating_sub(1));
                    lines.extend(options.choices.iter().enumerate().skip(top).take(room).map(|(index, id)| {
                        let marker = if id == &options.current { "● " } else { "  " };
                        let line = Line::from(vec![Span::styled(marker, Style::default().fg(Color::Green)), Span::raw(terminal_text(id))]);
                        picker_row(line, index == model_selected, focus_style)
                    }));
                } else {
                    lines.extend(panel_lines("このセッションはモデル切り替えに対応していません。", width));
                }
                frame.render_widget(Paragraph::new(lines).block(block), workspace);
            } else if workspace_view == Workspace::Skills {
                let block = workspace_panel(if skill_diagnostics.is_some() { "スキル診断 · Esc 戻る" } else { "スキル · Tab 追加 · ? 診断 · Esc 戻る" });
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
                    let matches: Vec<_> = matching_skills(&skills, &skill_name).collect();
                    skill_selected = skill_selected.min(matches.len().saturating_sub(1));
                    lines.extend(panel_lines(&format!("検索: {skill_name}▏  {} 件", matches.len()), width));
                    let mut detail = Vec::new();
                    if let Some(skill) = matches.get(skill_selected) {
                        let source = if skill.ambiguous { format!("同名 · {} · 追加不可", skill.source) } else { skill.source.clone() };
                        section_heading(&mut detail, width, if skill.ambiguous { Color::Yellow } else { Color::Magenta }, &source);
                        detail.extend(panel_lines(&skill.description, width));
                    } else {
                        lines.push(Line::raw(if skill_name.is_empty() { "候補なし · 名前を入力" } else { "候補なし · Tab で手動指定" }));
                    }
                    let room = height.saturating_sub(lines.len());
                    detail.truncate(room / 2);
                    let visible = room - detail.len();
                    let top = skill_selected.saturating_sub(visible.saturating_sub(1));
                    for (index, skill) in matches.into_iter().enumerate().skip(top).take(visible) {
                        let label = Line::from(vec![
                            Span::styled(format!("${}  ", skill.name), Style::default().fg(Color::Cyan)),
                            Span::raw(if skill.ambiguous { "同名".to_owned() } else { skill.source.clone() }),
                        ]);
                        lines.push(picker_row(label, index == skill_selected, focus_style));
                    }
                    lines.extend(detail);
                }
                frame.render_widget(Paragraph::new(lines).block(block), workspace);
            } else if workspace_view == Workspace::Sessions {
                let block = workspace_panel(format!("セッション  ·  {} 件", visible_sessions.len()));
                let inner = block.inner(workspace);
                let height = usize::from(inner.height);
                let width = usize::from(inner.width).max(1);
                let mut header = Vec::new();
                if busy {
                    header.push(Line::raw("読み込み中…"));
                } else if confirm_switch || confirm_origin.is_some() {
                    header.extend(
                        panel_lines(
                            if chat.as_ref().is_some_and(|c| c.capabilities.resume) {
                                "入力・コメントを破棄（Enter）"
                            } else {
                                "再開不可 · 会話と入力を破棄（Enter）"
                            },
                            width,
                        )
                        .map(|line| line.style(Style::default().fg(Color::Yellow))),
                    );
                } else if let Some(error) = &session_error {
                    header.extend(panel_lines(&terminal_text(error), width).take(height.saturating_sub(1)).map(|line| line.style(Style::default().fg(Color::Red))));
                } else if !filter.editing() {
                    let help = if filtered { "Enter 開く · u 分岐元の発言へ\n/ 検索 · t 表示名変更" }
                        else { "Enter 開く · u 分岐元の発言へ\n/ 検索 · t 表示名変更 · h/l 開閉" };
                    header.extend(panel_lines(help, width).map(|line| line.style(Style::default().fg(Color::Cyan))));
                }
                if !filtered && selected_session.is_none() && !busy && !confirm_switch && session_error.is_none() {
                    let hint = match new_provider {
                        Provider::Fx => "fx ACP · auto",
                        Provider::Pi => "Pi RPC · ツール無効",
                        Provider::Sakana => "Sakana Code · 単発・読取専用・再開不可",
                        Provider::Codex => "Codex App Server · 読取専用・承認確認",
                    };
                    header.extend(panel_lines(hint, width));
                }
                if let Some(title) = &filter.rename {
                    header.extend(panel_lines("Enter 保存 · 空欄で元に戻す · Esc 取消", width));
                    header.extend(wrap_lines(&format!("表示名: {title}▏"), usize::from(inner.width).max(1)).into_iter().map(Line::raw));
                } else if filter.searching || filtered {
                    let prompt = format!("検索: {}{}", filter.query, if filter.searching { "▏ Enter 確定" } else { " · Esc 解除" });
                    header.extend(wrap_lines(&prompt, usize::from(inner.width).max(1)).into_iter().map(Line::raw));
                }
                let height = height.saturating_sub(header.len());
                let mut lines = if filtered {
                    vec![]
                } else {
                    vec![picker_row(
                        Line::raw(format!("＋ 新規会話 · {}  Tab 切替", new_provider.label())),
                        selected_session.is_none(),
                        focus_style,
                    )]
                };
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .map(|time| time.as_secs() as i64);
                let mut focus_row = 0;
                let current_parent = sessions.iter().find(|r| r.entry.id == current_session).and_then(|r| r.parent);
                for &index in &visible_sessions {
                    let row = &sessions[index];
                    if !filtered && index == grouped_sessions && grouped_sessions != 0 {
                        lines.push(Line::styled("  ほかのセッション", Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD)));
                    }
                    if Some(index) == selected_session { focus_row = lines.len(); }
                    let session = &row.entry;
                    let active = if session.id == current_session { "● " } else if Some(index) == current_parent { "親 " } else { "  " };
                    let age = now.zip(session.updated_at).map(|(now, updated)| session_age(now, updated));
                    let mut line = Line::from(Span::styled(active, Style::default().fg(if active == "● " { Color::Green } else { Color::Yellow })));
                    if !filtered && let Some(tree) = &row.tree {
                        line.spans.push(Span::styled(tree.clone(), Style::default().fg(Color::Cyan)));
                        if row.folded { line.spans.push(Span::raw("▶ ")); }
                    } else if let Some(age) = age {
                        line.spans.push(Span::styled(format!("{age}  "), Style::default().add_modifier(Modifier::DIM)));
                    }
                    line.spans.push(Span::raw(row.title().to_owned()));
                    if !filtered && row.tree.is_some() && let Some(quote) = &row.legacy_quote {
                        line.spans.push(Span::raw(format!(" · {quote}")));
                    }
                    lines.push(picker_row(line, Some(index) == selected_session, focus_style));
                }
                if lines.is_empty() { lines.push(Line::raw("該当なし")); }
                let top = focus_row.saturating_sub(height.saturating_sub(1));
                header.extend(lines.into_iter().skip(top).take(height));
                frame.render_widget(Paragraph::new(header).block(block), workspace);
            } else if workspace_view == Workspace::Activity {
                let block = workspace_panel("アクティビティ");
                let inner = block.inner(workspace);
                let width = usize::from(inner.width).max(1);
                let mut lines = Vec::new();
                if let Some(report) = spec.report() {
                    let mut content = format!("基準 {} → 作業ツリー · {}", report.base.chars().take(12).collect::<String>(), report.check);
                    for row in report.rows.iter().filter(|row| row.is_check_diagnostic()) {
                        content.push_str(&format!("\n{}\n{}", row.title, row.detail));
                    }
                    append_section(&mut lines, width, "AEL · 最後の手動検査", &content);
                }
                if !notices.is_empty() {
                    let notices = notices.iter().rev().map(String::as_str).collect::<Vec<_>>().join("\n\n");
                    append_section(&mut lines, width, "fx の通知", &notices);
                }
                section_heading(&mut lines, width, Color::Magenta, &format!("ツール操作 · {} 件", tools.len()));
                for tool in tools.iter().rev() {
                    let kind = match tool.kind.as_deref() {
                        Some("execute") => "run",
                        Some(kind) => kind,
                        None => "tool",
                    };
                    let (status, color) = match tool.status.as_deref() {
                        Some("pending") => ("待機", Color::Yellow),
                        Some("in_progress") => ("実行中", Color::Cyan),
                        Some("completed") => ("完了", Color::Green),
                        Some("failed") => ("失敗", Color::Red),
                        Some(status) => (status, Color::Reset),
                        None => ("状態不明", Color::Reset),
                    };
                    let prefix = format!("{status}  [{kind}]  ");
                    let title = tool_label(tool, true);
                    let offset = Span::raw(&prefix).width();
                    if offset + 10 <= width {
                        for (i, mut line) in panel_lines(&title, width - offset).enumerate() {
                            let label = if i == 0 { prefix.clone() } else { " ".repeat(offset) };
                            line.spans.insert(0, Span::styled(label, Style::default().fg(color)));
                            lines.push(line);
                        }
                    } else {
                        lines.extend(panel_lines(&format!("{prefix}{title}"), width));
                    }
                }
                if tools.is_empty() {
                    lines.push(Line::styled("ツール通知なし", Style::default().add_modifier(Modifier::DIM)));
                }
                if let Some((log, diagnostics)) = &diagnostics {
                    let diagnostic_text = if diagnostics.is_empty() {
                        "このセッションの診断なし"
                    } else {
                        diagnostics
                    };
                    append_section(
                        &mut lines,
                        width,
                        "診断ログ · 最新 16 KiB",
                        &format!("{log:?}\n\n{diagnostic_text}"),
                    );
                }
                let height = usize::from(inner.height);
                activity_top = activity_top.min(lines.len().saturating_sub(height));
                let visible: Vec<_> = lines.into_iter().skip(activity_top).take(height).collect();
                frame.render_widget(Paragraph::new(visible).block(block), workspace);
            } else {
                let title = if send_preview.is_some() {
                    "送信内容の確認".to_owned()
                } else if sticky_view.is_some() {
                    "引用の付箋".to_owned()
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
                } else if let Some(view) = &sticky_view {
                    if let Some(answer) = stickies.answers().find_map(|(quote, pair)| (quote == &view.quote).then_some(pair)) {
                        append_section(&mut lines, width, "回答済み · y: チャットの下書きへ / Esc: 戻る",
                            &format!("質問: {}\n\n{}", terminal_text(&answer.0), safe_sticky_text(&answer.1)));
                    } else if view.job.is_some() {
                        append_section(&mut lines, width, "回答待ち · Esc: 中止", &view.question);
                    } else {
                        append_section(&mut lines, width, "質問入力 · Enter: 付箋に質問 / Esc: 戻る", &format!("› {}▏", view.question));
                    }
                    if let Some(error) = &view.error { append_section(&mut lines, width, "付箋", &terminal_text(error)); }
                    if let Some(quote) = quote_text(&message, &view.quote) { append_section(&mut lines, width, "引用", quote); }
                } else {
                    if let Some(quote) = quote_preview.as_ref().and_then(|quote| quote_text(&message, quote)) {
                        if let Some(text) = &draft {
                            append_section(&mut lines, width, "コメント入力", &format!("› {text}▏\n\n{quote}"));
                        } else {
                            append_section(&mut lines, width, "引用 · y: 返信の下書き / z: 付箋 / c: コメント", quote);
                        }
                    }
                    for (index, comment) in comments.iter().enumerate().rev() {
                        let quote = quote_text(&message, &comment.quote).unwrap_or("（引用を表示できません）");
                        append_section(&mut lines, width, &format!("#{} コメント", index + 1), &format!("{}\n\n引用: {quote}", comment.text));
                    }
                    for (quote, (question, answer)) in stickies.answers().rev() {
                        if let Some(text) = quote_text(&message, quote) {
                            append_section(&mut lines, width, "付箋 · 回答済み", &format!("引用: {text}\n質問: {}\n\n{}", terminal_text(&question), safe_sticky_text(&answer)));
                        }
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
            let previous_width = std::mem::replace(&mut viewport_width, area.width);
            
            if let Some(index) = opened {
                let entry = &message[index];
                
                let width = text_width(&entry.role, area.width);
                if previous_width != 0 && previous_width != area.width {
                    detail_top = Some(reflow_detail(&entry.text, text_width(&entry.role, previous_width), width,
                        detail_top.unwrap_or(detail_first_row), &mut cursor, &mut selection_anchor));
                }
                if let Some(range) = origin_range.take() {
                    if let Some((first, last)) = quote_positions(&entry.text, width, range) {
                        cursor = BodyCursor { row: first.0, col: first.1 };
                        selection_anchor = Some(last);
                        detail_top = Some(first.0);
                    } else {
                        cursor = BodyCursor::default();
                    }
                }
                let wrapped = wrap_lines(&entry.text, width);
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
            let following = chat.is_some() && follow_tail;
            let position = (!following).then(|| history_position.filter(|(row, _)| *row == top_row).map(|(_, position)| position)
                .or_else(|| history_layout.position_at(top_row))).flatten();
            let reflow = history_layout.width != area.width;
            history_layout.update(&message, area.width, &comments, &tool_markers);
            if reflow && let Some(row) = position.and_then(|position| history_layout.row_at(position)) { top_row = row; }
            let anchored_row = top_row;
            let rows = history_layout.rows();
            let selection = history_layout.messages.get(selected).cloned().unwrap_or(0..0);
            let (selected_start, selected_end) = (selection.start, selection.end);

            if reveal_selection && height > 0 {
                let end = selected_end.min(selected_start + height);
                top_row = top_row.clamp(end.saturating_sub(height), selected_start);
                reveal_selection = false;
            }

            let last_top = rows.len().saturating_sub(height);
            top_row = if following {
                last_top
            } else {
                top_row.min(last_top)
            };
            history_position = position.filter(|_| top_row == anchored_row).or_else(|| history_layout.position_at(top_row)).map(|position| (top_row, position));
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
        };
        terminal.draw(|frame| {
            render_screen(frame);
            if let Some(editor) = &mut draft_editor { editor.render(frame); }
        })?;

        let quota_visible = chat.as_ref().is_some_and(|c| c.capabilities.quota)
            && workspace_view == Workspace::Home
            && !right_area.is_empty();
        if quota_visible && quota_job.is_none() && Instant::now() >= quota_next {
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || { let _ = sender.send(crate::fx::PlanQuota::fetch()); });
            quota_job = Some(receiver);
            quota_next = Instant::now() + Duration::from_secs(15 * 60);
        }
        let timeout = if busy || commit_job.is_some() {
            Some(Duration::from_millis(30))
        } else if rex_editor.is_some() || leaf_job.is_some() || note_job.is_some() || (quota_visible && quota_job.is_some())
            || sticky_view.as_ref().is_some_and(|view| view.job.is_some())
            || (workspace_view == Workspace::Spec && spec.job.is_some())
            || (workspace_view == Workspace::Review && proposal_review.waiting()) {
            Some(Duration::from_millis(100))
        } else if matches!(workspace_view, Workspace::Activity | Workspace::Note) {
            Some(Duration::from_millis(250))
        } else if quota_visible {
            Some(quota_next.saturating_duration_since(Instant::now()))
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
            Some(Event::Paste(text)) if workspace_view == Workspace::Sessions => {
                if filter.editing() {
                    session_error = filter.edit(Some(&text), &mut session_index).err();
                }
                continue;
            }
            Some(Event::Paste(text)) if workspace_view == Workspace::Review => {
                proposal_review.paste(&text);
                continue;
            }
            Some(Event::Paste(text)) if editing_draft => {
                if let Some(editor) = &mut draft_editor && matches!(editor.mode, EditMode::Insert) {
                    editor.buffer.paste(&text);
                }
                continue;
            }
            Some(Event::Mouse(_)) if editing_draft => continue,
            Some(Event::Paste(text)) if workspace_view == Workspace::Skills && skill_diagnostics.is_none() => {
                let name = text.trim().trim_start_matches('$');
                if !name.is_empty() && name.chars().all(skill_name_char) && skill_name.len() + name.len() <= 64 {
                    skill_name.push_str(name);
                    skill_selected = 0;
                }
                continue;
            }
            Some(Event::Paste(text)) if sticky_view.is_some() => {
                if let Some(view) = &mut sticky_view && view.job.is_none() && !stickies.has(&view.quote) {
                    for ch in text.chars().map(|ch| if ch.is_whitespace() { ' ' } else { ch }).filter(|ch| !ch.is_control()) {
                        if view.question.len() + ch.len_utf8() > 8192 { break; }
                        view.question.push(ch);
                    }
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
                let used: usize = attachments.iter().map(|image| image.size).sum();
                let remaining = if attachments.len() >= MAX_ATTACHMENTS { 0 } else { MAX_IMAGE_BYTES - used };
                match Attachment::from_paste(&text, remaining) {
                    Ok(Some(attachment)) => {
                        attachments.push(attachment);
                        attachment_index = attachments.len() - 1;
                        editor_error = None;
                    }
                    Ok(None) => input.paste(&text),
                    Err(err) => editor_error = Some(format!("添付: {err}")),
                }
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
                        Workspace::Sessions if !busy && !filter.editing() => {
                            scroll(&mut session_index, count);
                            session_index = session_index.clamp(first, last);
                            confirm_switch = false;
                            confirm_origin = None;
                            continue;
                        }
                        Workspace::Sessions => continue,
                        Workspace::Skills if skill_diagnostics.is_none() => {
                            scroll(&mut skill_selected, count);
                            continue;
                        }
                        Workspace::Review => {
                            proposal_review.move_selection(mouse.kind == MouseEventKind::ScrollDown, count);
                            continue;
                        }
                        Workspace::Spec => {
                            spec.navigate(mouse.kind == MouseEventKind::ScrollDown, count);
                            continue;
                        }
                        Workspace::Models => {
                            if let Some(options) = &models {
                                scroll(&mut model_selected, count);
                                model_selected = model_selected.min(options.choices.len().saturating_sub(1));
                            }
                            continue;
                        }
                        Workspace::Skills | Workspace::Note | Workspace::Git => &mut extra_top,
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

        let cancel_command = !editing_draft && composing && key.code == KeyCode::Enter && key.modifiers.is_empty()
            && key.kind == KeyEventKind::Press && input.text.trim() == "/cancel" && attachments.is_empty();
        if cancel_key(key) || cancel_command {
            if cancel_command { input = Composer::default(); }
            if turn_active && !cancelling {
                if let Some(cancel) = prompt_cancel.take() { cancel.send()?; }
                cancelling = true;
            }
            continue;
        }

        if rex_editor.is_some() { continue; }
        if let Some(editor) = &mut draft_editor {
            if let Some(exit) = editor.key(key) {
                if exit == DraftExit::Apply {
                    editor.buffer.top = 0;
                    input = std::mem::take(&mut editor.buffer);
                }
                draft_editor = None;
            }
            continue;
        }

        if let Some(view) = &mut sticky_view {
            match key.code {
                KeyCode::Esc if view.job.is_some() => {
                    view.job = None;
                    view.error = Some("質問を中止しました".into());
                }
                KeyCode::Esc => { sticky_view = None; comments_top = 0; }
                KeyCode::PageUp => comments_top = comments_top.saturating_sub(10),
                KeyCode::PageDown => comments_top = comments_top.saturating_add(10),
                KeyCode::Char('y') if key.modifiers.is_empty() && stickies.has(&view.quote) => {
                    if let Some((question, answer)) = stickies.answers().find_map(|(quote, pair)| (quote == &view.quote).then_some(pair))
                        && let Some(quote) = quote_text(&message, &view.quote)
                    {
                        append_quote_draft(&mut input, &format!("{}\n質問: {question}\n\n回答:\n{}\n", sticky::quoted(quote), sticky::quoted(&answer)));
                        sticky_view = None;
                        workspace_only = false;
                        composing = true;
                    }
                }
                _ if view.job.is_some() || stickies.has(&view.quote) => {}
                KeyCode::Enter if key.kind == KeyEventKind::Press && key.modifiers.is_empty() && !view.question.trim().is_empty() => {
                    if let Some(error) = &stickies.error {
                        view.error = Some(error.clone());
                    } else if let Some(quote) = quote_text(&message, &view.quote) {
                        view.error = None;
                        view.job = Some(sticky::ask(quote.to_owned(), view.question.trim().to_owned()));
                    }
                }
                KeyCode::Backspace => { view.question.pop(); }
                KeyCode::Char(ch) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !ch.is_control() && view.question.len() + ch.len_utf8() <= 8192 => view.question.push(ch),
                _ => {}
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
                        match chat.send(&mut message, prompt, &mut Vec::new(), None) {
                            Ok(index) => selected = index,
                            Err(err) => { editor_error = Some(format!("送信: {err}")); continue; }
                        }
                        opened = None;
                        selection_anchor = None;
                        follow_tail = true;
                        turn_active = true;
                        separator_clock = Instant::now();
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

        if workspace_view == Workspace::Models {
            if key.modifiers.is_empty() {
                match key.code {
                    KeyCode::Esc => { workspace_view = Workspace::Home; workspace_only = false; }
                    KeyCode::Up | KeyCode::Char('k') => model_selected = model_selected.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => {
                        if let Some(options) = &models {
                            model_selected = (model_selected + 1).min(options.choices.len().saturating_sub(1));
                        }
                    }
                    KeyCode::Enter if !busy && key.kind == KeyEventKind::Press => {
                        if let (Some(chat), Some(options)) = (&chat, &models)
                            && let Some(id) = options.choices.get(model_selected).filter(|id| *id != &options.current)
                        {
                            match chat.requests.send(ChatRequest::SetModel(id.clone())) {
                                Ok(()) => { busy = true; model_error = None; }
                                Err(_) => model_error = Some("エージェントとの接続が切れています".into()),
                            }
                        }
                    }
                    _ => {}
                }
            }
            continue;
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
            let pending_origin = confirm_origin.take();
            if !busy && filter.editing() {
                if key.code == KeyCode::Esc { session_error = None; }
                match key.code {
                    KeyCode::Esc if filter.rename.is_some() => filter.rename = None,
                    KeyCode::Esc => {
                        filter = SessionFilter::default();
                        session_index = selected_session.map_or(0, |i| i + 1);
                    }
                    KeyCode::Enter if key.kind == KeyEventKind::Press && session_error.is_none() => {
                        if let (Some(title), Some(i)) = (&filter.rename, selected_session) {
                            match sessions[i].rename(title) {
                                Ok(()) => {
                                    filter = SessionFilter::default();
                                    session_index = i + 1;
                                }
                                Err(err) => session_error = Some(format!("表示名の保存: {err}")),
                            }
                        } else {
                            filter.searching = false;
                        }
                    }
                    KeyCode::Backspace => session_error = filter.edit(None, &mut session_index).err(),
                    KeyCode::Char(ch) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                        session_error = filter.edit(Some(&ch.to_string()), &mut session_index).err();
                    }
                    _ => {}
                }
                continue;
            }
            if !busy && key.modifiers.is_empty() {
                if key.code == KeyCode::Tab && !filtered && key.kind == KeyEventKind::Press {
                    session_index = 0;
                    new_provider = new_provider.next();
                    confirm_switch = false;
                    session_error = None;
                    continue;
                }
                if matches!(key.code, KeyCode::Char('/' | 't')) {
                    confirm_switch = false;
                    session_error = None;
                    if key.code == KeyCode::Char('/') {
                        // 検索結果からツリーへ戻るときも選択した枝を表示する。
                        for row in &mut sessions { row.folded = false; }
                        if !filtered { session_index = selected_session.map_or(0, |i| i + 1); }
                        filter.searching = true;
                    } else if selected_session.is_some() {
                        filter.rename = Some(String::new());
                    } else {
                        session_error = Some("会話を選んでください".into());
                    }
                    continue;
                }
                if filtered && key.code == KeyCode::Esc {
                    session_index = selected_session.map_or(0, |i| i + 1);
                    filter = SessionFilter::default();
                    confirm_switch = false;
                    session_error = None;
                    continue;
                }
                if filtered && selected_session.is_none() { continue; }
                if !filtered && matches!(key.code, KeyCode::Char('h' | 'l')) {
                    confirm_switch = false;
                    if let Some(i) = selected_session && sessions.get(i + 1).is_some_and(|r| r.parent == Some(i)) {
                        sessions[i].folded = key.code == KeyCode::Char('h');
                    }
                    continue;
                }
                let confirm_jump = pending_origin.is_some() && key.code == KeyCode::Enter;
                if key.kind == KeyEventKind::Press && (key.code == KeyCode::Char('u') || confirm_jump) {
                    confirm_switch = false;
                    if let Some(chat) = &chat {
                        let result = if confirm_jump {
                            Ok(pending_origin)
                        } else if let Some(row) = selected_session.map(|index| &sessions[index]) {
                            read_branch(&row.entry.id)
                        } else { Ok(None) };
                        session_error = match result {
                            Ok(Some(branch)) if !confirm_jump && (!input.text.is_empty() || !attachments.is_empty() || quote_preview.is_some() || comments_unsaved || failed_draft.is_some()) => {
                                confirm_origin = Some(branch);
                                None
                            }
                            Ok(Some(branch)) => match chat.requests.send(ChatRequest::SwitchSession(
                                Provider::Fx,
                                Some(branch.parent.clone()),
                                SessionSwitch::Origin(branch),
                            )) {
                                Ok(()) => {
                                    busy = true;
                                    None
                                }
                                Err(_) => Some("エージェントとの接続が切れています".into()),
                            },
                            Ok(None) => Some("この会話には分岐元がありません".into()),
                            Err(err) => Some(format!("分岐情報の読み込み: {err}")),
                        };
                    }
                    continue;
                }
                match key.code {
                    KeyCode::Esc => {
                        workspace_view = Workspace::Home;
                        confirm_switch = false;
                    }
                    KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp => {
                        let step = if key.code == KeyCode::PageUp { 10 } else { 1 };
                        session_index = session_index.saturating_sub(step).max(first);
                        confirm_switch = false;
                    }
                    KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown => {
                        let step = if key.code == KeyCode::PageDown { 10 } else { 1 };
                        session_index = session_index.saturating_add(step).min(last);
                        confirm_switch = false;
                    }
                    KeyCode::Enter if key.kind == KeyEventKind::Press => {
                        let target = selected_session.map(|index| &sessions[index]).map(|row| &row.entry);
                        if target.is_some_and(|session| session.id == current_session) {
                            workspace_view = Workspace::Home;
                        } else if !confirm_switch
                            && ((!chat.as_ref().is_some_and(|c| c.capabilities.resume) && !message.is_empty())
                                || failed_draft.is_some()
                                || !input.text.is_empty()
                                || !attachments.is_empty()
                                || draft.is_some()
                                || quote_preview.is_some()
                                || comments_unsaved)
                        {
                            confirm_switch = true;
                        } else if let Some(chat) = &chat {
                            let (destination, id) = match target {
                                Some(row) => {
                                    let (p, id) = Provider::split(&row.id)?;
                                    (p, Some(id.to_owned()))
                                }
                                None => (new_provider, None),
                            };
                            if chat
                                .requests
                                .send(ChatRequest::SwitchSession(destination, id, SessionSwitch::Ordinary))
                                .is_err()
                            {
                                session_error = Some("エージェントとの接続が切れています".into());
                                continue;
                            }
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

        if workspace_view == Workspace::Review {
            if busy {
                continue;
            }
            let blocked = !input.text.is_empty() || !attachments.is_empty() || comments_unsaved
                || failed_draft.is_some() || quote_preview.is_some() || draft.is_some();
            if !proposal_review.has_request() && key.code == KeyCode::Char('H')
                && key.kind == KeyEventKind::Press && chat.is_some()
            {
                proposal_review.handoff(&current_session, &owners);
                continue;
            }
            if proposal_review.inspecting() && key.kind == KeyEventKind::Press
                && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
            {
                match key.code {
                    KeyCode::Char(c @ ('B' | 'N')) => {
                        if let Some((peer, number)) = proposal_review.peer(c == 'B')
                            && let Some(chat) = &chat
                        {
                            if blocked {
                                proposal_review.failed("未送信の入力を整理してください");
                                continue;
                            }
                            if let Ok((provider, id)) = Provider::split(&peer)
                                && matches!(provider, Provider::Fx | Provider::Pi)
                                && number > 0
                            {
                                busy = chat
                                    .requests
                                    .send(ChatRequest::SwitchSession(
                                        provider,
                                        Some(id.to_owned()),
                                        SessionSwitch::Peer(number),
                                    ))
                                    .is_ok();
                            }
                        }
                        continue;
                    }
                    KeyCode::Char('D') => {
                        editor_error = open_leaf(terminal, chat.is_some(), busy, &mut leaf_job, crate::leaf::Document::CodeDiff)?;
                        continue;
                    }
                    KeyCode::Char('d') => {
                        spec.preferred_entity = proposal_review.spec_key();
                        spec.refresh();
                        workspace_view = Workspace::Spec;
                        continue;
                    }
                    KeyCode::Char('a') => {
                        activity_top = 0;
                        workspace_view = Workspace::Activity;
                        continue;
                    }
                    KeyCode::Char('q') => {
                        if let Some(question) = proposal_review.question() {
                            append_quote_draft(&mut input, &question);
                            composing = true;
                            workspace_view = Workspace::Home;
                            workspace_only = false;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            if proposal_review.has_request() {
                if key.code == KeyCode::Enter
                    && key.kind == KeyEventKind::Press
                    && key.modifiers.is_empty()
                    && let Some(target) = proposal_review.destination(&current_session)
                    && let Some(chat) = &chat
                {
                    if blocked {
                        proposal_review.failed("未送信の入力を整理してください");
                        continue;
                    }
                    busy = chat
                        .requests
                        .send(ChatRequest::SwitchSession(target, None, SessionSwitch::Handoff))
                        .is_ok();
                    if !busy {
                        proposal_review.failed("接続が切れました");
                    }
                    continue;
                }
                if let Some(chat) = &chat
                    && let Some(prompt) =
                        proposal_review.request_key(key, &current_session, right_area.width, &mut owners)
                {
                    match proposal_review
                        .send_check(&prompt)
                        .and_then(|check| chat.send(&mut message, prompt, &mut Vec::new(), Some(check)))
                    {
                        Ok(index) => selected = index,
                        Err(err) => { proposal_review.failed(&err.to_string()); continue; }
                    }
                    review_sending = true;
                    workspace_view = Workspace::Home;
                    workspace_only = false;
                    opened = None;
                    selection_anchor = None;
                    follow_tail = true;
                    turn_active = true;
                    separator_clock = Instant::now();
                    cancelled = false;
                    turn_message = selected;
                    busy = true;
                }
                continue;
            }
            let destination = (chat.is_some() && !busy).then_some(current_session.as_str());
            if proposal_review.key(key, right_area.width, destination) {
                workspace_view = Workspace::Home;
                workspace_only = false;
            }
            continue;
        }

        if !composing && draft.is_none() && send_preview.is_none() && key.kind == KeyEventKind::Press
            && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
        {
            if key.code == KeyCode::Char('R') && chat.is_some() {
                if review_sending || proposal_review.has_request() {
                    editor_error = Some("レビュー依頼を送信中、または再確認待ちです".into());
                } else {
                    match review::ReviewPane::from_turn(&current_session, &message, opened.unwrap_or(selected)) {
                        Ok(mut pane) => {
                            pane.restore_selection(&proposal_review);
                            proposal_review = pane;
                            workspace_view = Workspace::Review;
                            workspace_only = compact;
                        }
                        Err(err) => editor_error = Some(if err.kind() == io::ErrorKind::NotFound {
                            "このターンは未紐づけ、または提案が見つかりません".into()
                        } else { format!("未紐づけ: {}", terminal_text(&err.to_string())) }),
                    }
                }
                continue;
            }
            if key.code == KeyCode::Char('M') && chat.is_some() {
                model_selected = models.as_ref().and_then(|options| options.choices.iter().position(|id| *id == options.current)).unwrap_or(0);
                model_error = None;
                workspace_view = Workspace::Models;
                workspace_only = compact;
                continue;
            }
            if key.code == KeyCode::Char('Y') && !history_area.is_empty() {
                let text = message.get(opened.unwrap_or(selected)).and_then(|entry| {
                    if let (Some(_), Some(anchor)) = (opened, selection_anchor) {
                        let range = selected_range(&entry.text, text_width(&entry.role, viewport_width),
                            anchor, (cursor.row, cursor.col))?;
                        entry.text.get(range)
                    } else {
                        Some(entry.text.as_str())
                    }
                });
                editor_error = Some(match text.filter(|text| !text.is_empty()) {
                    Some(text) => match workspace::copy_text(text) {
                        Ok(()) => "クリップボードにコピーしました".into(),
                        Err(err) => format!("コピー: {err}"),
                    },
                    None => "コピーする本文がありません".into(),
                });
                continue;
            }
            let document = match key.code {
                KeyCode::Char('D') => Some(Ok(crate::leaf::Document::CodeDiff)),
                KeyCode::Char('L') if !history_area.is_empty() => Some(crate::leaf::turn_text(
                    &message, opened.unwrap_or(selected), turn_active.then_some(turn_message),
                ).map(crate::leaf::Document::Turn)),
                _ => None,
            };
            if let Some(document) = document {
                editor_error = match document {
                    Ok(document) => open_leaf(terminal, chat.is_some(), busy, &mut leaf_job, document)?,
                    Err(err) => Some(format!("Leaf: {err}")),
                };
                continue;
            }
        }
        let shortcut = !composing && draft.is_none() && key.kind == KeyEventKind::Press && key.modifiers.is_empty();
        if workspace_view == Workspace::Spec && !right_area.is_empty() && !composing
            && draft.is_none() && send_preview.is_none() && key.modifiers.is_empty()
        {
            match key.code {
                KeyCode::Esc => {
                    workspace_view = Workspace::Home;
                    workspace_only = false;
                    continue;
                }
                KeyCode::Char('j') | KeyCode::Down => { spec.navigate(true, 1); continue; }
                KeyCode::Char('k') | KeyCode::Up => { spec.navigate(false, 1); continue; }
                KeyCode::PageDown => { spec.page(true); continue; }
                KeyCode::PageUp => { spec.page(false); continue; }
                KeyCode::Char('r') if shortcut => { spec.refresh(); continue; }
                KeyCode::Enter if shortcut => { spec.toggle_detail(); continue; }
                KeyCode::Char('q') if shortcut && chat.is_some() => {
                    if let Some(report) = spec.report()
                        && let Some(row) = report.rows.get(spec.selected)
                    {
                        if !input.text.is_empty() || !attachments.is_empty() || failed_draft.is_some() || quote_preview.is_some() {
                            editor_error = Some("質問を作る前に下書き・添付を整理してください".into());
                        } else {
                            let key = row.entity.as_deref().unwrap_or("未指定");
                            let location = row.location.as_ref().map_or_else(|| "未指定".into(), crate::ael::Location::label);
                            input.text = format!("この AEL の変更について説明してください。\n基準: {} → 作業ツリー\n仕様: {key}\n場所: {location}\n{}\n{}\n", report.base, row.title, row.detail);
                            input.cursor = input.text.len();
                            composing = true;
                            workspace_only = false;
                        }
                    }
                    continue;
                }
                KeyCode::Char('g') if shortcut => {
                    if let Some(report) = spec.report()
                        && let Some(location) = report.rows.get(spec.selected).and_then(|row| row.location.as_ref())
                    {
                        editor_error = match location.local_file(&report.root) {
                            Ok(path) => open_editor(terminal, chat.is_some(), &path, location.line, 1)?,
                            Err(err) => Some(format!("コードを開けません: {err}")),
                        };
                    } else if !spec.detail { spec.toggle_detail(); }
                    continue;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('w') if shortcut && compact && workspace_only => {
                workspace_only = false;
                continue;
            }
            KeyCode::Esc if compact && workspace_only && draft.is_none() => {
                workspace_only = false;
                continue;
            }
            KeyCode::Char('$')
                if chat.is_some()
                    && !composing
                    && draft.is_none()
                    && key.kind == KeyEventKind::Press
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT) =>
            {
                if provider != Provider::Fx {
                    editor_error = Some("スキル一覧は fx 専用です".into());
                    continue;
                }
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
            KeyCode::Char('r') if shortcut => {
                if review_sending {
                    editor_error = Some("レビュー依頼の応答中です".into());
                    continue;
                }
                if !proposal_review.has_request() { proposal_review.reload(); }
                workspace_view = Workspace::Review;
                workspace_only = compact;
                continue;
            }
            KeyCode::Char('n') | KeyCode::Char('t') | KeyCode::Char('d') if shortcut => {
                let view = match key.code {
                    KeyCode::Char('n') => Workspace::Note,
                    KeyCode::Char('t') => Workspace::Git,
                    _ => Workspace::Spec,
                };
                workspace_only = compact;
                if workspace_view != view {
                    extra_top = 0;
                    workspace_view = view;
                }
                if view == Workspace::Spec && spec.review.is_none() { spec.refresh(); }
                if view == Workspace::Git {
                    git_text = workspace::git_status().unwrap_or_else(|err| format!("Git: {err}"));
                }
                continue;
            }
            KeyCode::Char('e') if shortcut && !right_area.is_empty() && workspace_view == Workspace::Note => {
                let path = std::path::Path::new(NOTE_PATH);
                let editable = match path.symlink_metadata() {
                    Ok(meta) => meta.is_file(),
                    Err(err) => err.kind() == io::ErrorKind::NotFound,
                };
                editor_error = if !editable {
                    Some("Note の通常ファイルを開けません".into())
                } else if note_job.is_some() {
                    Some("Note の編集ペインはすでに開いています".into())
                } else if let Some(anchor) = crate::rex_edit::anchor() {
                    match crate::rex_edit::edit_note(anchor, path.to_owned()) {
                        Ok(job) => { note_job = Some(job); None }
                        Err(err) => Some(format!("Note: {err}")),
                    }
                } else if busy {
                    Some("応答が終わってから Note を編集してください".into())
                } else {
                    open_editor(terminal, chat.is_some(), path, 1, 1)?
                };
                continue;
            }
            KeyCode::PageUp | KeyCode::PageDown if right_area.is_empty() && send_preview.is_none() => {
                follow_tail = false;
                let offset = if opened.is_some() { detail_top.get_or_insert(detail_first_row) } else { &mut top_row };
                let step = usize::from(history_area.height).max(1);
                *offset = if key.code == KeyCode::PageUp { offset.saturating_sub(step) } else { offset.saturating_add(step) };
                continue;
            }
            KeyCode::PageUp | KeyCode::PageDown if matches!(workspace_view, Workspace::Note | Workspace::Git) => {
                extra_top = if key.code == KeyCode::PageUp { extra_top.saturating_sub(10) } else { extra_top.saturating_add(10) };
                continue;
            }
            KeyCode::Char('s') if shortcut && !busy => {
                if proposal_review.has_request() {
                    editor_error = Some("r でレビュー依頼を確認または取消してください".into());
                    continue;
                }
                if let Some(chat) = &chat {
                    if chat.requests.send(ChatRequest::ListSessions).is_err() {
                        editor_error = Some("エージェントとの接続が切れています".into());
                        continue;
                    }
                    workspace_only = compact;
                    workspace_view = Workspace::Sessions;
                    new_provider = provider;
                    sessions.clear();
                    filter = SessionFilter::default();
                    grouped_sessions = 0;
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
                        if chat.is_some() {
                            let result = if comments_write_blocked {
                                Err(io::Error::other("元の保存ファイルを上書きできません"))
                            } else {
                                comment_path(&current_session).and_then(|path| save_comments(&path, &comments, &message))
                            };
                            comments_unsaved = result.is_err();
                            if let Err(err) = result { editor_error = Some(format!("コメントの保存: {err}")); }
                        }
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
                    KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL && key.kind == KeyEventKind::Press => {
                        match crate::rex_edit::Job::start(&input.text, input.cursor) {
                            Ok(Some(job)) => rex_editor = Some(job),
                            Ok(None) => draft_editor = Some(DraftEditor::new(&input)),
                            Err(err) => {
                                editor_error = Some(format!("Rex: {err}"));
                                draft_editor = Some(DraftEditor::new(&input));
                            }
                        }
                    }
                    KeyCode::Char('g') if key.modifiers == KeyModifiers::CONTROL && key.kind == KeyEventKind::Press => {
                        if input.text.is_empty() && attachments.is_empty() {
                            if let Some(index) = failed_draft {
                                recover_draft(&mut message, &mut failed_draft, &mut input, &mut attachments);
                                attachment_index = 0;
                                history_layout.invalidate_from(index);
                            }
                        }
                    }
                    KeyCode::Tab if key.modifiers.is_empty() && !attachments.is_empty() => {
                        attachment_index = (attachment_index + 1) % attachments.len();
                    }
                    KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL && key.kind == KeyEventKind::Press => {
                        if let Some(image) = attachments.get(attachment_index) {
                            editor_error = image.preview().err().map(|err| format!("画像: {err}"));
                        }
                    }
                    KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL && key.kind == KeyEventKind::Press => {
                        if attachment_index < attachments.len() {
                            attachments.remove(attachment_index);
                            attachment_index = attachment_index.min(attachments.len().saturating_sub(1));
                        }
                    }
                    KeyCode::Enter if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                        if !busy && (!input.text.trim().is_empty() || !attachments.is_empty()) {
                            match chat.send(&mut message, input.text.clone(), &mut attachments, None) {
                                Ok(index) => selected = index,
                                Err(err) => { editor_error = Some(format!("送信: {err}")); continue; }
                            }
                            input = Composer::default();
                            attachment_index = 0;
                            history_attachment = None;
                            opened = None;
                            selection_anchor = None;
                            follow_tail = true;
                            turn_active = true;
                            separator_clock = Instant::now();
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

        if shortcut && chat.is_some() && workspace_view == Workspace::Comments
            && matches!(key.code, KeyCode::Char('y' | 'z'))
            && let Some(quote) = &quote_preview
        {
            if key.code == KeyCode::Char('y') {
                if let Some(text) = quote_text(&message, quote) {
                    append_quote_draft(&mut input, &format!("{}\n", sticky::quoted(text)));
                    workspace_only = false;
                    composing = true;
                }
            } else if !busy {
                if provider != Provider::Fx {
                    editor_error = Some("付箋の単発質問は fx の会話でのみ使えます".into());
                    continue;
                }
                sticky_view = Some(sticky::View::new(quote.clone()));
                comments_top = 0;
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
                selected = (selected + 1).min(message.len() - 1);
                reveal_selection = true;
            }

            (None, KeyCode::Char('k')) if !message.is_empty() => {
                follow_tail = false;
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
                detail_first_row = 0;
            }

            (Some(index), KeyCode::Char(key @ ('h' | 'j' | 'k' | 'l'))) => {
                history_attachment = None;
                let entry = &message[index];
                let lines = wrap_lines(&entry.text, text_width(&entry.role, viewport_width));
                cursor.move_by_key(&lines, key);
                detail_top = None;
            }

            (index, KeyCode::Tab) if shortcut => {
                if let Some(entry) = message.get(index.unwrap_or(selected)).filter(|entry| !entry.attachments.is_empty()) {
                    let at = history_attachment.filter(|(id, _)| *id == entry.id)
                        .map_or(0, |(_, at)| (at + 1) % entry.attachments.len());
                    history_attachment = Some((entry.id, at));
                    editor_error = Some(format!("添付 {}/{}: {} · o: 開く", at + 1, entry.attachments.len(), entry.attachments[at].name));
                }
            }

            (index, KeyCode::Char('o')) if shortcut => {
                if let Some(entry) = message.get(index.unwrap_or(selected)) {
                    let chosen = history_attachment.filter(|(id, _)| *id == entry.id).map(|(_, at)| at);
                    let markup = crate::markdown::markup(&entry.text);
                    if let Some(attachment) = chosen.and_then(|at| entry.attachments.get(at)).or_else(|| {
                        (markup.links.is_empty() && entry.attachments.len() == 1).then(|| &entry.attachments[0])
                    }) {
                        editor_error = attachment.preview().err().map(|err| format!("画像: {err}"));
                        continue;
                    }
                    let link = if index.is_some() {
                        let at = selected_range(&entry.text, text_width(&entry.role, viewport_width),
                            (cursor.row, cursor.col), (cursor.row, cursor.col)).map(|range| range.start);
                        markup.links.iter().find(|link| at.is_some_and(|at| link.source.contains(&at)))
                    } else if markup.links.len() == 1 && entry.attachments.is_empty() {
                        markup.links.first()
                    } else {
                        None
                    };
                    editor_error = if let Some(link) = link {
                        let target = &entry.text[link.target.clone()];
                        let path = std::path::Path::new(target);
                        if crate::markdown::web_link(target) {
                            workspace::open_web_link(target).err().map(|err| format!("リンク: {err}"))
                        } else if link.image {
                            let pasted_by_user = matches!(entry.role, Role::User) && link.source == link.target;
                            workspace::preview_image(path, pasted_by_user).err().map(|err| format!("画像: {err}"))
                        } else if !busy {
                            match workspace::local_file(path) {
                                Ok(path) => open_editor(terminal, chat.is_some(), &path, 1, 1)?,
                                Err(err) => Some(format!("リンク: {err}")),
                            }
                        } else {
                            Some("応答が終わってからファイルを開いてください".into())
                        }
                    } else if !entry.attachments.is_empty() {
                        Some("Tab で添付を選んで o、リンクは発言を開いて o".into())
                    } else if !markup.links.is_empty() {
                        Some("発言を開き、リンクにカーソルを合わせて o を押してください".into())
                    } else {
                        None
                    };
                }
            }

            (index, KeyCode::Char('f')) if shortcut && !busy => {
                if proposal_review.has_request() {
                    editor_error = Some("r でレビュー依頼を確認または取消してください".into());
                    continue;
                }
                if chat.as_ref().is_some_and(|c| !c.capabilities.fork) {
                    editor_error = Some(format!("{} は分岐に対応していません", provider.label()));
                    continue;
                }
                if let (Some(chat), Some(entry)) = (&chat, message.get(index.unwrap_or(selected))) {
                    if !input.text.is_empty() || !attachments.is_empty() || comments_unsaved {
                        editor_error = Some("分岐する前に下書き・未保存のコメントを整理してください".into());
                        continue;
                    }
                    let branch = Branch { parent: current_session.clone(), user: entry.role == Role::User, text: entry.text.clone(), range: 0..0 };
                    match chat.requests.send(ChatRequest::Fork(branch)) {
                        Ok(()) => busy = true,
                        Err(_) => editor_error = Some("エージェントとの接続が切れています".into()),
                    }
                }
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
                        workspace_only = compact;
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
