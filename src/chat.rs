use crate::backend::{
    self, ModelOptions, PermissionRequest, PromptCancel, PromptEvent, PromptRejected, Provider,
    SessionHistory, ToolUpdate, terminal_text,
};
use crate::{
    Message, Role,
    attachment::Attachment,
    prop_review::SendCheck,
    session::{self, Branch, SessionRow, SessionSwitch},
    workspace,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::mpsc,
    time::{SystemTime, UNIX_EPOCH},
};
pub enum ChatEvent {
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
    Switched(Result<session::Loaded, String>, SessionSwitch),
}

const SKILL_WARNING: &str = "skill discovery warning: candidate ";
const CONTEXT_NOTICE: &str = "[context] skill descriptions shortened: ";

#[derive(Default)]
struct ReplyFilter {
    pending: String,
    passthrough: bool,
}

impl ReplyFilter {
    fn push(
        &mut self,
        text: &str,
        mut emit: impl FnMut(ChatEvent) -> io::Result<()>,
    ) -> io::Result<()> {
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
        let context_notice = trimmed
            .strip_prefix(CONTEXT_NOTICE)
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
    assert_eq!(
        notices[1],
        "[context] skill descriptions shortened: 2; source=compiled default"
    );
}

pub type ForkOpener = Box<dyn FnOnce(String) -> Result<(), String> + Send + Sync>;

pub enum ChatRequest {
    Prompt(String, Vec<serde_json::Value>, Option<SendCheck>),
    ListSessions,
    SwitchSession(Provider, Option<String>, SessionSwitch),
    Fork(Branch, Option<ForkOpener>),
    SetModel(String),
}

pub struct ChatConnection {
    pub requests: mpsc::Sender<ChatRequest>,
    pub initial_session: String,
    pub capabilities: backend::Capabilities,
    pub events: mpsc::Receiver<ChatEvent>,
    pub diagnostics: Diagnostics,
}

impl ChatConnection {
    pub fn send(
        &self,
        conversation: &mut Conversation,
        text: String,
        attachments: &mut Vec<Attachment>,
        record: Option<SendCheck>,
    ) -> io::Result<usize> {
        if !attachments.is_empty() {
            if !self.capabilities.images {
                return Err(io::Error::other("画像添付に対応していません"));
            }
            let encoded: usize = attachments
                .iter()
                .map(|file| file.size.div_ceil(3) * 4)
                .sum();
            if serde_json::to_vec(&text)?.len() + encoded > 7 * 1024 * 1024 {
                return Err(io::Error::other(
                    "本文と添付が送信サイズの上限を超えています",
                ));
            }
        }
        let blocks = attachments
            .iter()
            .map(Attachment::block)
            .collect::<io::Result<Vec<_>>>()?;
        self.requests
            .send(ChatRequest::Prompt(text.clone(), blocks, record))
            .map_err(io::Error::other)?;
        Ok(conversation.begin_turn(text, std::mem::take(attachments)))
    }
}

pub struct Diagnostics {
    pub path: PathBuf,
    reader: File,
    start: u64,
}

impl Diagnostics {
    fn open() -> io::Result<(Self, File)> {
        let configured = std::env::var_os("AGENT_DESK_FX_LOG");
        let path = configured.as_ref().map_or_else(
            || {
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                std::env::temp_dir()
                    .join(format!("agent-desk-fx-{}-{stamp}.log", std::process::id()))
            },
            PathBuf::from,
        );
        let mut options = OpenOptions::new();
        options
            .append(true)
            .create(true)
            .create_new(configured.is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let writer = options.open(&path)?;
        let start = writer.metadata()?.len();
        let reader = File::open(&path)?;
        Ok((
            Self {
                path,
                reader,
                start,
            },
            writer,
        ))
    }

    pub fn recent(&mut self) -> io::Result<String> {
        const LIMIT: u64 = 16 * 1024;
        let end = self.reader.metadata()?.len();
        let start = end.saturating_sub(LIMIT).max(self.start.min(end));
        self.reader.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        self.reader
            .by_ref()
            .take(end - start)
            .read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes)
            .lines()
            .map(terminal_text)
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

pub(crate) fn tool_status<'a>(
    tools: &'a [ToolUpdate],
    turn_tools: &BTreeSet<String>,
    writing: bool,
) -> Option<std::borrow::Cow<'a, str>> {
    let mut current = tools
        .iter()
        .rev()
        .filter(|tool| turn_tools.contains(&tool.id));
    let mut active = current.clone().filter(|tool| {
        matches!(
            tool.status.as_deref(),
            None | Some("pending" | "in_progress")
        )
    });
    if let Some(tool) = active.next() {
        let label = tool_label(tool, false);
        let others = active.count();
        return Some(if others == 0 {
            label
        } else {
            format!("+{others} · {label}").into()
        });
    }
    // 開始と完了が同じ描画周期に届く短い操作でも、次の出力まで直前の操作を確認できるようにする。
    if writing {
        return None;
    }
    current
        .next()
        .map(|tool| format!("last: {}", tool_label(tool, true)).into())
}

pub(crate) fn tool_label(tool: &ToolUpdate, finished: bool) -> std::borrow::Cow<'_, str> {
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
    let target = tool
        .target
        .as_deref()
        .or(tool.title.as_deref())
        .filter(|target| {
            !target.eq_ignore_ascii_case(activity)
                && !target.eq_ignore_ascii_case(kind)
                && !tool
                    .kind
                    .as_deref()
                    .is_some_and(|name| target.eq_ignore_ascii_case(name))
        });
    match target {
        Some(target) => format!("{activity} ({target})").into(),
        None => activity.into(),
    }
}

#[test]
fn chat_shows_only_tools_that_are_active_in_the_current_turn() {
    let mut tools = Vec::new();
    for (id, kind, status) in [
        ("stale", "edit", "in_progress"),
        ("one", "read", "in_progress"),
        ("two", "search", "pending"),
    ] {
        tools.push(ToolUpdate {
            id: id.into(),
            starts_call: true,
            title: None,
            target: None,
            kind: Some(kind.into()),
            status: Some(status.into()),
        });
    }
    tools[1].title = Some("Read".into());
    tools[1].target = Some("src/tui.rs".into());
    tools[2].title = Some("symbol".into());
    let turn_tools = BTreeSet::from(["one".into(), "two".into()]);
    assert_eq!(
        tool_status(&tools, &turn_tools, false).as_deref(),
        Some("+1 · searching (symbol)")
    );
    tools[2].status = Some("completed".into());
    assert_eq!(
        tool_status(&tools, &turn_tools, true).as_deref(),
        Some("reading (src/tui.rs)")
    );
    tools[1].target = None;
    assert_eq!(
        tool_status(&tools, &turn_tools, false).as_deref(),
        Some("reading")
    );
    tools[1].status = Some("failed".into());
    assert_eq!(
        tool_status(&tools, &turn_tools, false).as_deref(),
        Some("last: search (symbol)")
    );
    assert_eq!(tool_status(&tools, &turn_tools, true), None);
    assert_eq!(tool_status(&tools, &BTreeSet::new(), false), None);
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
    record_tool(
        &mut tools,
        ToolUpdate {
            id: "one".into(),
            starts_call: true,
            title: Some("ファイルを読む".into()),
            kind: Some("read".into()),
            target: Some("src/tui.rs".into()),
            status: Some("in_progress".into()),
        },
    );
    record_tool(
        &mut tools,
        ToolUpdate {
            id: "one".into(),
            starts_call: false,
            title: None,
            target: None,
            kind: None,
            status: Some("completed".into()),
        },
    );
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].title.as_deref(), Some("ファイルを読む"));
    assert_eq!(tools[0].status.as_deref(), Some("completed"));
    assert_eq!(tools[0].target.as_deref(), Some("src/tui.rs"));
}

/// UI は通信中に終了した場合に true を返し、子プロセスの停止を依頼する。
pub fn run(
    target: Option<String>,
    ui: impl FnOnce(ChatConnection) -> io::Result<bool>,
) -> backend::BackendResult<()> {
    let (diagnostics, log) = Diagnostics::open()?;
    let (mut session, history) =
        backend::connect(Some(log), Some(workspace::note_instructions()), target).map_err(
            |err| io::Error::other(format!("{err}（fx の診断ログ: {:?}）", diagnostics.path)),
        )?;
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
                    let result = session::list(session.as_mut()).map_err(|err| err.to_string());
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
                ChatRequest::Fork(branch, open) => {
                    let created =
                        session::fork(session.as_mut(), branch).map_err(|err| err.to_string());
                    let event = if let Some(open) = open {
                        ChatEvent::ForkTab(created.and_then(open))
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
                    if outgoing.send(event).is_err() {
                        break;
                    }
                    continue;
                }
                ChatRequest::SwitchSession(provider, target, intent) => {
                    let result = session::switch(
                        session.as_mut(),
                        &mut external,
                        &active_abort,
                        provider,
                        target,
                    )
                    .map_err(|err| format!("{}: {err}", provider.label()));
                    if result.is_ok() {
                        active_provider = provider;
                        disconnected = false;
                    }
                    if outgoing.send(ChatEvent::Switched(result, intent)).is_err() {
                        break;
                    }
                    continue;
                }
            };
            if disconnected {
                let error = "接続が切れました。会話を再開するか、別の宛先を選んでください";
                if outgoing
                    .send(ChatEvent::Done(Err(error.into()), None))
                    .is_err()
                {
                    break;
                }
                continue;
            }
            let _lease = match std::env::current_dir()
                .and_then(|cwd| crate::agents::lease(&cwd, active_provider))
            {
                Ok(lease) => lease,
                Err(e) => {
                    if outgoing
                        .send(ChatEvent::Done(Err(e.to_string()), None))
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            let mut filter = ReplyFilter::default();
            let emit = |event| outgoing.send(event).map_err(io::Error::other);
            let before = record
                .as_ref()
                .map(|_| crate::agent_diff::Snapshot::capture());
            // 作業ツリー取得中にも提案や判定が書き換わるため、通信の直前に再照合する。
            if let Some(check) = record {
                let id = active_provider.key(external.as_ref().unwrap_or(&session).id());
                if let Err(err) = check.validate(&id, &message) {
                    if outgoing
                        .send(ChatEvent::Done(Err(err.to_string()), None))
                        .is_err()
                    {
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
                        if let Some(event) = std::mem::take(&mut filter).finish() {
                            emit(event)?;
                        }
                        emit(ChatEvent::Image(image.clone()))
                    }
                    PromptEvent::Tool(tool) => {
                        if tool.starts_call
                            && let Some(event) = std::mem::take(&mut filter).finish()
                        {
                            emit(event)?;
                        }
                        emit(ChatEvent::Tool(tool))
                    }
                },
                &mut |request| {
                    let (answer, response) = mpsc::channel();
                    if outgoing
                        .send(ChatEvent::Permission(request.clone(), answer))
                        .is_err()
                    {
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
            disconnected = result
                .as_ref()
                .is_err_and(|err| !err.is::<PromptRejected>());
            let refused = matches!(
                result
                    .as_ref()
                    .err()
                    .and_then(|err| err.downcast_ref::<PromptRejected>()),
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

    let result = ui(ChatConnection {
        requests,
        initial_session,
        events,
        diagnostics,
        capabilities,
    });
    // 応答待ちで終了するときは、通信スレッドを待つ前に子プロセスを止める。
    let interrupted = !matches!(result, Ok(false));
    if interrupted {
        if let Some(stop) = external_abort.lock().unwrap().take() {
            let _ = stop();
        }
        abort()?;
    }
    let closed = worker
        .join()
        .map_err(|_| "fx 通信スレッドが異常終了しました")?
        .close();
    result?;
    if !interrupted {
        closed?;
    }
    Ok(())
}

#[derive(Default)]
pub struct Conversation {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolUpdate>,
    pub notices: VecDeque<String>,
    pub tool_markers: BTreeMap<usize, Vec<usize>>,
    pub turn_tools: BTreeSet<String>,
    pub reply_index: Option<usize>,
    pub active: bool,
    pub cancelling: bool,
    pub writing: bool,
    after_tool: bool,
    prompt_cancel: Option<PromptCancel>,
}

impl Conversation {
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            messages,
            ..Self::default()
        }
    }

    pub fn restore(&mut self, history: SessionHistory) -> Option<ModelOptions> {
        *self = Self::default();
        for (id, mut item) in history.messages.into_iter().enumerate() {
            if item.role == Role::User
                && let Some(input) = crate::tasks::team::planning_input(&item.text)
            {
                item.text = input;
            }
            if !item.markers.is_empty() {
                self.tool_markers.insert(id, item.markers);
            }
            self.messages.push(Message {
                attachments: item.attachments,
                id,
                role: item.role,
                text: item.text,
            });
        }
        for tool in history.tools {
            record_tool(&mut self.tools, tool);
        }
        history.model
    }

    pub(crate) fn begin_turn(&mut self, text: String, attachments: Vec<Attachment>) -> usize {
        let id = self.messages.len();
        self.active = true;
        self.messages.push(Message {
            id,
            role: Role::User,
            text,
            attachments,
        });
        id
    }

    fn reply(&mut self) -> usize {
        self.writing = true;
        *self.reply_index.get_or_insert_with(|| {
            let id = self.messages.len();
            self.messages.push(Message {
                attachments: Vec::new(),
                id,
                role: Role::Agent,
                text: String::new(),
            });
            id
        })
    }

    pub fn text(&mut self, text: &str) -> usize {
        let index = self.reply();
        if let Some(at) =
            crate::fx::append_reply(&mut self.messages[index].text, text, &mut self.after_tool)
        {
            self.tool_markers.entry(index).or_default().push(at);
        }
        index
    }

    pub fn image(&mut self, image: &serde_json::Value) -> usize {
        let index = self.reply();
        if let Err(err) = crate::fx::append_image(&mut self.messages[index].attachments, image) {
            self.messages[index]
                .text
                .push_str(&format!("\n[画像を表示できません: {err}]"));
        }
        index
    }

    pub fn notice(&mut self, text: String) {
        if self.notices.len() == 20 {
            self.notices.pop_front();
        }
        self.notices.push_back(terminal_text(&text));
    }

    pub fn tool(&mut self, tool: ToolUpdate) {
        if tool.starts_call {
            self.after_tool = true;
            self.writing = false;
        }
        self.turn_tools.insert(tool.id.clone());
        record_tool(&mut self.tools, tool);
    }

    pub fn started(&mut self, cancel: PromptCancel) -> io::Result<()> {
        if self.cancelling {
            return cancel.send();
        }
        self.prompt_cancel = Some(cancel);
        Ok(())
    }

    pub fn cancel(&mut self) -> io::Result<()> {
        if self.active && !self.cancelling {
            if let Some(cancel) = self.prompt_cancel.take() {
                cancel.send()?;
            }
            self.cancelling = true;
        }
        Ok(())
    }

    pub fn answer(
        &mut self,
        answer: mpsc::Sender<Option<usize>>,
        choice: Option<usize>,
    ) -> io::Result<()> {
        self.cancelling |= choice.is_none();
        answer
            .send(if self.cancelling { None } else { choice })
            .map_err(io::Error::other)
    }

    pub fn finish(&mut self) -> BTreeSet<String> {
        self.active = false;
        self.prompt_cancel = None;
        self.cancelling = false;
        self.writing = false;
        self.reply_index = None;
        self.after_tool = false;
        std::mem::take(&mut self.turn_tools)
    }
}

#[test]
fn early_cancel_reaches_late_start_and_denies_pending_permission() {
    let mut chat = Conversation {
        active: true,
        ..Default::default()
    };
    chat.cancel().unwrap();
    let (tx, rx) = mpsc::channel();
    chat.started(PromptCancel(Box::new(move || {
        tx.send(()).map_err(io::Error::other)
    })))
    .unwrap();
    rx.try_recv().unwrap();
    let (answer, choice) = mpsc::channel();
    chat.answer(answer, Some(0)).unwrap();
    assert_eq!(choice.try_recv().unwrap(), None);
    chat.finish();
    assert!(!chat.active && !chat.cancelling);
}

#[test]
fn restored_planning_text_is_user_only_and_keeps_images() {
    let input = "  original\n依頼: \"test\"";
    let (_, prompt) = crate::tasks::team::Planning::begin(
        crate::tasks::team::Mode::Auto,
        "parent",
        input,
        &crate::agents::Desk::default(),
    )
    .unwrap();
    let image =
        serde_json::json!({"type":"image","mimeType":"image/png","data":"iVBORw0KGgoxMjM0"});
    let msg = |role, text| backend::HistoryMessage {
        role,
        text,
        markers: vec![],
        attachments: vec![],
        message_id: None,
    };
    let mut user = msg(Role::User, prompt.clone());
    user.attachments
        .push(Attachment::from_acp(&image, 1, 1024).unwrap());
    let mut chat = Conversation::default();
    chat.restore(SessionHistory {
        messages: vec![
            user,
            msg(Role::Agent, prompt.clone()),
            msg(Role::User, input.into()),
        ],
        ..Default::default()
    });
    assert_eq!(chat.messages[0].text, input);
    assert_eq!(chat.messages[0].attachments.len(), 1);
    assert_eq!(chat.messages[1].text, prompt);
    assert_eq!(chat.messages[2].text, input);
}

#[test]
fn replay_replaces_streamed_reply_and_tool_boundaries() {
    let mut chat = Conversation::default();
    assert_eq!(chat.text("前"), 0);
    chat.tool(ToolUpdate {
        id: "old".into(),
        starts_call: true,
        title: None,
        kind: None,
        target: None,
        status: None,
    });
    assert_eq!(chat.text("後"), 0);
    assert_eq!(chat.tool_markers[&0].len(), 1);
    chat.restore(SessionHistory {
        messages: vec![backend::HistoryMessage {
            role: Role::Agent,
            text: "a\n\nb".into(),
            markers: vec![3],
            attachments: vec![],
            message_id: None,
        }],
        ..Default::default()
    });
    assert!(chat.tools.is_empty() && chat.turn_tools.is_empty());
    assert_eq!(chat.tool_markers[&0], [3]);
    assert_eq!(chat.text("新しい応答"), 1);
    assert_eq!(chat.messages[0].text, "a\n\nb");
}

#[test]
fn activity_is_bounded_and_reset_on_switch() {
    let mut chat = Conversation::default();
    for i in 0..1000 {
        chat.notice(format!("notice {i}"));
        chat.tool(ToolUpdate {
            id: i.to_string(),
            starts_call: true,
            title: Some("詳細".into()),
            target: Some("note.md".into()),
            kind: None,
            status: None,
        });
        chat.finish();
    }
    assert_eq!(chat.notices.len(), 20);
    assert_eq!(chat.notices[0], "notice 980");
    assert_eq!(chat.tools.len(), 100);
    assert_eq!(chat.tools[0].id, "900");
    assert_eq!(chat.tools[0].description(), "詳細 · note.md");
    chat.restore(SessionHistory::default());
    assert!(chat.tools.is_empty() && chat.notices.is_empty());
}
