use crate::attachment::{Attachment, MAX_ATTACHMENTS, MAX_IMAGE_BYTES};
use crate::Role;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Debug)]
pub struct PromptRejected(String);

impl std::fmt::Display for PromptRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session/prompt: {}", self.0)
    }
}

impl Error for PromptRejected {}

pub enum PromptEvent<'a> {
    Started(PromptCancel),
    Text(&'a str),
    Image(&'a Value),
    Tool(ToolUpdate),
}

pub struct ToolUpdate {
    pub id: String,
    pub starts_call: bool,
    pub title: Option<String>,
    pub target: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
}

impl ToolUpdate {
    fn parse(update: &Value) -> Option<Self> {
        let id = update["toolCallId"].as_str().filter(|id| !id.is_empty())?;
        fn text(value: &Value) -> Option<&str> {
            value.as_str().map(str::trim).filter(|s| !s.is_empty())
        }
        let field = |key: &str| text(&update[key]).map(terminal_text);
        let input = &update["rawInput"];
        let kind = if update["name"] == "glob_files" { Some("search") } else { text(&update["kind"]) };
        let subject = match kind {
            Some("search") => text(&input["query"]).or_else(|| text(&input["pattern"])),
            Some("fetch") => text(&input["url"]).and_then(|url| url.split(['?', '#']).next())
                .filter(|url| !url.is_empty() && !url.contains('@')),
            // 引数に秘密情報が含まれうるので、状態行にはコマンド名だけを出す。
            Some("execute") => text(&input["command"]).and_then(|command| command.split_whitespace().next())
                .filter(|word| word.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(&b))),
            _ => None,
        };
        let path = update["locations"].as_array().and_then(|locations| {
            locations.iter().find_map(|location| text(&location["path"]))
        }).or_else(|| {
            matches!(kind, Some("read" | "edit" | "search" | "delete" | "move"))
                .then(|| text(&input["path"])).flatten()
        });
        let target = subject.map(terminal_text).or_else(|| path.map(|path| {
            let relative = std::env::current_dir().ok().and_then(|cwd| {
                std::path::Path::new(path).strip_prefix(cwd).ok().and_then(|path| path.to_str().filter(|path| !path.is_empty()))
            });
            terminal_text(relative.unwrap_or(path))
        }));
        Some(Self {
            id: id.to_owned(),
            starts_call: update["sessionUpdate"] == "tool_call",
            title: field("title").or_else(|| field("name")),
            target,
            kind: kind.map(terminal_text),
            status: field("status"),
        })
    }
}

#[test]
fn tool_updates_only_extract_displayable_targets() {
    let target = |value| ToolUpdate::parse(&value).unwrap().target;
    assert_eq!(target(json!({"toolCallId":"t", "kind":"read", "locations":[{"path":"src/tui.rs"}]})).as_deref(), Some("src/tui.rs"));
    assert_eq!(target(json!({"toolCallId":"t", "kind":"search", "rawInput":{"pattern":"result\nnext"}})).as_deref(), Some("result\\nnext"));
    assert_eq!(target(json!({"toolCallId":"t", "name":"glob_files", "kind":"read", "rawInput":{"pattern":"src/**/*.rs"}})).as_deref(), Some("src/**/*.rs"));
    assert_eq!(target(json!({"toolCallId":"t", "kind":"execute", "title":"Running", "rawInput":{"command":"cargo test --token=secret"}})).as_deref(), Some("cargo"));
    assert_eq!(target(json!({"toolCallId":"t", "kind":"execute", "rawInput":{"command":"TOKEN=secret cargo test"}})), None);
    assert_eq!(target(json!({"toolCallId":"t", "kind":"fetch", "rawInput":{"url":"https://example.org/docs?token=secret"}})).as_deref(), Some("https://example.org/docs"));
}

#[derive(Clone)]
pub struct PermissionRequest {
    description: String,
    options: Vec<(String, String)>,
}

impl PermissionRequest {
    fn parse(params: &Value) -> Option<Self> {
        let tool = &params["toolCall"];
        let tool_id = tool["toolCallId"].as_str().filter(|id| !id.is_empty())?;
        let title = tool["title"].as_str().filter(|title| !title.trim().is_empty())
            .or_else(|| tool["name"].as_str())
            .unwrap_or(tool_id);
        let mut description = terminal_text(title);
        for (key, label) in [("rawInput", "入力"), ("locations", "対象"), ("content", "詳細")] {
            if let Some(value) = tool.get(key).filter(|value| !value.is_null()) {
                let detail = serde_json::to_string_pretty(value).ok()?;
                let detail = detail.lines().map(terminal_text).collect::<Vec<_>>().join("\n");
                description.push_str(&format!("\n{label}: {detail}"));
            }
        }

        let mut options = Vec::new();
        for option in params["options"].as_array()? {
            let id = option["optionId"].as_str()?;
            let name = option["name"].as_str()?;
            let kind = match option["kind"].as_str()? {
                "allow_once" => "今回だけ許可",
                "allow_always" => "今後も許可",
                "reject_once" => "今回だけ拒否",
                "reject_always" => "今後も拒否",
                _ => return None,
            };
            if id.is_empty() || options.iter().any(|(known, _)| known == id) {
                return None;
            }
            options.push((id.to_owned(), format!("{kind}: {}", terminal_text(name))));
        }
        (!options.is_empty()).then_some(Self { description, options })
    }

    pub fn display(&self) -> String {
        let mut display = format!("{}\n\n選択肢:", self.description);
        for (index, (_, label)) in self.options.iter().enumerate() {
            display.push_str(&format!("\n{}: {label}", index + 1));
        }
        display
    }

    pub fn choice(&self, input: &str) -> Option<usize> {
        let index = input.trim().parse::<usize>().ok()?.checked_sub(1)?;
        (index < self.options.len()).then_some(index)
    }

    fn selected_id(&self, index: usize) -> Option<&str> {
        self.options.get(index).map(|(id, _)| id.as_str())
    }
}

pub(crate) fn terminal_text(text: &str) -> String {
    let mut safe = String::new();
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            safe.extend(ch.escape_default());
        } else {
            safe.push(ch);
        }
    }
    safe
}

#[test]
fn permission_requires_a_valid_explicit_choice() {
    let mut params = json!({
        "toolCall": { "toolCallId": "tool", "title": "操作\u{1b}[2J", "rawInput": { "path": "example.txt" } },
        "options": [
            { "optionId": "accept", "kind": "allow_once", "name": "承認" },
            { "optionId": "deny", "kind": "reject_once", "name": "拒否" }
        ]
    });
    let request = PermissionRequest::parse(&params).unwrap();
    assert!(request.display().contains("example.txt"));
    assert!(!request.display().contains('\u{1b}'));
    assert_eq!(request.choice(""), None);
    assert_eq!(request.choice("0"), None);
    assert_eq!(request.choice("3"), None);
    assert_eq!(request.selected_id(request.choice("2").unwrap()), Some("deny"));

    params["options"][1]["optionId"] = json!("accept");
    assert!(PermissionRequest::parse(&params).is_none());
}

pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub updated_at: Option<i64>,
}

// ACP の更新日時はタイムゾーン付きの形式だけを受け付け、秒未満は表示に使わない。
fn parse_updated_at(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let number = |start, end| -> Option<i64> {
        let digits: &[u8] = bytes.get(start..end)?;
        digits.iter().all(u8::is_ascii_digit).then_some(())?;
        text.get(start..end)?.parse().ok()
    };
    if !matches!(bytes.get(..19)?, [_, _, _, _, b'-', _, _, b'-', _, _, b'T' | b't', _, _, b':', _, _, b':', _, _]) {
        return None;
    }
    let year = number(0, 4)?;
    let month = usize::try_from(number(5, 7)?).ok()?;
    let day = number(8, 10)?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let month = month.checked_sub(1)?;
    let hour = number(11, 13)?;
    let minute = number(14, 16)?;
    let second = number(17, 19)?;
    if year == 0 || !(1..=*months.get(month)?).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut zone = 19;
    if bytes.get(zone) == Some(&b'.') {
        let digits = bytes[zone + 1..].iter().take_while(|byte| byte.is_ascii_digit()).count();
        if digits == 0 { return None; }
        zone += 1 + digits;
    }
    let offset = match &bytes[zone..] {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let hours = number(zone + 1, zone + 3)?;
            let minutes = number(zone + 4, zone + 6)?;
            if hours > 23 || minutes > 59 { return None; }
            let seconds = hours * 3600 + minutes * 60;
            if *sign == b'-' { -seconds } else { seconds }
        }
        _ => return None,
    };
    let leap_days = |y| y / 4 - y / 100 + y / 400;
    let days = (year - 1970) * 365 + leap_days(year - 1) - leap_days(1969)
        + months[..month].iter().sum::<i64>() + day - 1;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

#[test]
fn parses_session_updates_with_timezones() {
    assert_eq!(parse_updated_at("1970-01-01T09:00:01.500+09:00"), Some(1));
    assert_eq!(parse_updated_at("1969-12-31T23:00:00-01:00"), Some(0));
    assert_eq!(parse_updated_at("2000-02-29T00:00:00Z"), Some(951_782_400));
    assert_eq!(parse_updated_at("1900-02-29T00:00:00Z"), None);
    assert_eq!(parse_updated_at("2026-12-09T00:00:00"), None);
    assert_eq!(parse_updated_at("２０２６-12-09T00:00:00Z"), None);
}

pub struct HistoryMessage {
    pub role: Role,
    pub text: String,
    pub markers: Vec<usize>,
    pub attachments: Vec<Attachment>,
    message_id: Option<String>,
}

pub struct ModelOptions {
    pub current: String,
    pub choices: Vec<String>,
}

impl ModelOptions {
    fn parse(result: &Value) -> Option<Self> {
        let model = result["configOptions"].as_array()?.iter()
            .find(|option| option["id"] == "model" && option["type"] == "select")?;
        let current = model["currentValue"].as_str()?.to_owned();
        let mut seen = HashSet::new();
        let choices = model["options"].as_array()?.iter().filter_map(|option| option["value"].as_str())
            .filter(|id| !id.is_empty() && seen.insert(*id)).map(str::to_owned).collect::<Vec<_>>();
        (!current.is_empty() && !choices.is_empty()).then_some(Self { current, choices })
    }
}

#[test]
fn model_options_use_only_the_reported_model_choices() {
    assert!(ModelOptions::parse(&json!({})).is_none());
    let result = json!({ "configOptions": [
        { "id": "provider", "type": "select", "currentValue": "codex", "options": [{ "value": "codex" }] },
        { "id": "model", "type": "select", "currentValue": "one", "options": [
            { "value": "one" }, { "value": "one" }, { "value": "two" }, { "value": 3 }
        ] }
    ] });
    let options = ModelOptions::parse(&result).unwrap();
    assert_eq!(options.current, "one");
    assert_eq!(options.choices, ["one", "two"]);
}

#[derive(Default)]
pub struct SessionHistory {
    pub model: Option<ModelOptions>,
    pub messages: Vec<HistoryMessage>,
    pub tools: VecDeque<ToolUpdate>,
}

pub struct PromptCancel {
    input: Arc<Mutex<ChildStdin>>,
    request_id: u64,
}

impl PromptCancel {
    pub fn send(self) -> io::Result<()> {
        cancel_prompt(&mut *lock_input(&self.input)?, self.request_id)
    }
}

fn lock_input(input: &Mutex<ChildStdin>) -> io::Result<MutexGuard<'_, ChildStdin>> {
    input.lock().map_err(|_| io::Error::other("fx の標準入力を操作できません"))
}

fn cancel_prompt(input: &mut ChildStdin, request_id: u64) -> io::Result<()> {
    // 完了と中止が交差しても別のターンを止めないよう、プロンプトの要求 ID を指定する。
    let notification = json!({ "jsonrpc": "2.0", "method": "$/cancel_request", "params": { "id": request_id } });
    writeln!(input, "{notification}")?;
    input.flush()
}

pub struct FxSession {
    child: Arc<Mutex<Child>>,
    input: Arc<Mutex<ChildStdin>>,
    reader: BufReader<ChildStdout>,
    session_id: String,
    capabilities: Value,
    session_instructions: Option<String>,
    next_request_id: u64,
}

impl FxSession {
    pub fn connect(
        log: Option<std::fs::File>,
        session_instructions: Option<String>,
        target: Option<String>,
    ) -> Result<(Self, SessionHistory), Box<dyn Error>> {
        let fx_stderr = match (log, std::env::var_os("AGENT_DESK_FX_LOG")) {
            (Some(file), _) => Stdio::from(file),
            (None, Some(path)) => Stdio::from(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)?,
            ),

            (None, None) => Stdio::inherit(),
        };

        let mut child = Command::new("fx")
            .args(["acp", "--auto"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(fx_stderr)
            .spawn()?;

        let mut input = child.stdin.take().ok_or("fxの標準入力なし")?;
        let output = child.stdout.take().ok_or("fxの標準出力なし")?;
        let mut reader = BufReader::new(output);

        let capabilities = match initialize(&mut input, &mut reader) {
            Ok(capabilities) => capabilities,
            Err(error) => {
                drop(input);
                drop(reader);
                let _ = child.wait();
                return Err(error);
            }
        };

        let mut session = Self {
            child: Arc::new(Mutex::new(child)),
            input: Arc::new(Mutex::new(input)),
            reader,
            session_id: String::new(),
            capabilities,
            session_instructions,
            next_request_id: 2,
        };
        match session.switch_session(target) {
            Ok(history) => Ok((session, history)),
            Err(error) => {
                let _ = session.close();
                Err(error)
            }
        }
    }

    pub fn id(&self) -> &str {
        &self.session_id
    }

    pub fn list_sessions(&mut self) -> Result<Vec<SessionInfo>, Box<dyn Error>> {
        if !self.capabilities["sessionCapabilities"]["list"].is_object()
            || self.capabilities["loadSession"].as_bool() != Some(true)
        {
            return Err("fx はセッションの一覧・読み込みに対応していません".into());
        }
        let cwd = current_cwd()?;
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut seen_ids = HashSet::new();
        let mut sessions = Vec::new();
        loop {
            let request_id = self.take_request_id();
            let result = session_request(&mut *lock_input(&self.input)?, &mut self.reader, request_id,
                "session/list", json!({ "cwd": cwd, "cursor": cursor }), |_| {})?;
            for entry in result["sessions"].as_array().ok_or("セッション一覧がありません")? {
                if entry["cwd"].as_str() != Some(cwd.as_str()) {
                    continue;
                }
                if let Some(id) = entry["sessionId"].as_str().filter(|id| !id.is_empty()) {
                    if seen_ids.insert(id.to_owned()) {
                        let title = entry["title"].as_str().filter(|title| !title.trim().is_empty()).unwrap_or(id);
                        sessions.push(SessionInfo {
                            id: id.to_owned(),
                            title: terminal_text(title),
                            updated_at: entry["updatedAt"].as_str().and_then(parse_updated_at),
                        });
                    }
                }
            }
            let Some(next) = result["nextCursor"].as_str() else { return Ok(sessions) };
            if !seen_cursors.insert(next.to_owned()) {
                return Err("セッション一覧のページが繰り返されました".into());
            }
            cursor = Some(next.to_owned());
        }
    }

    pub fn switch_session(&mut self, target: Option<String>) -> Result<SessionHistory, Box<dyn Error>> {
        let request_id = self.take_request_id();
        let mut history = SessionHistory::default();
        let mut after_tool = false;
        let result = match &target {
            None => session_request(&mut *lock_input(&self.input)?, &mut self.reader, request_id,
                "session/new", new_session_params(&current_cwd()?, &self.capabilities, self.session_instructions.as_deref()), |_| {})?,
            Some(id) => {
                let params = json!({ "sessionId": id, "cwd": current_cwd()?, "mcpServers": [] });
                session_request(&mut *lock_input(&self.input)?, &mut self.reader, request_id,
                    "session/load", params, |params| {
                        if params["sessionId"].as_str() != Some(id.as_str()) { return; }
                        replay_message(&mut history.messages, &mut after_tool, id, params);
                        let update = &params["update"];
                        if matches!(update["sessionUpdate"].as_str(), Some("tool_call" | "tool_call_update"))
                            && let Some(tool) = ToolUpdate::parse(update)
                        {
                            if history.tools.len() >= 200 { history.tools.pop_front(); }
                            history.tools.push_back(tool);
                        }
                    })?
            }
        };
        history.model = ModelOptions::parse(&result);
        self.session_id = match target {
            Some(id) => id,
            None => result["sessionId"].as_str().filter(|id| !id.is_empty()).ok_or("セッション ID がありません")?.to_owned(),
        };
        Ok(history)
    }

    pub fn set_model(&mut self, id: &str) -> Result<ModelOptions, Box<dyn Error>> {
        let request_id = self.take_request_id();
        let params = json!({ "sessionId": self.session_id, "configId": "model", "value": id });
        let result = session_request(&mut *lock_input(&self.input)?, &mut self.reader, request_id,
            "session/set_config_option", params, |_| {})?;
        ModelOptions::parse(&result).ok_or_else(|| "fx の応答にモデル設定がありません".into())
    }

    fn take_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    pub fn prompt(
        &mut self,
        message: &str,
        images: Vec<Value>,
        on_event: impl FnMut(PromptEvent<'_>) -> std::io::Result<()>,
        on_permission: impl FnMut(&PermissionRequest) -> std::io::Result<Option<usize>>,
    ) -> Result<bool, Box<dyn Error>> {
        let request_id = self.take_request_id();
        send_prompt(
            &self.input,
            &mut self.reader,
            &self.session_id,
            request_id,
            message,
            images,
            on_event,
            on_permission,
        )
    }

    pub fn abort_handle(&self) -> impl FnOnce() -> std::io::Result<()> + use<> {
        let child = Arc::clone(&self.child);
        move || {
            let mut child = child.lock().map_err(|_| std::io::Error::other("fx のプロセスを操作できません"))?;
            if child.try_wait()?.is_none() {
                child.kill()?;
            }
            Ok(())
        }
    }

    pub fn close(self) -> Result<(), Box<dyn Error>> {
        let Self { child, input, reader, .. } = self;
        drop(input);
        drop(reader);

        let status = child.lock().map_err(|_| "fx のプロセスを操作できません")?.wait()?;
        if !status.success() {
            return Err(format!("fxが異常終了: {status}").into());
        }

        Ok(())
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct PlanQuota {
    pub five_hours: Option<u8>,
    pub week: Option<u8>,
}

impl PlanQuota {
    pub fn fetch() -> Self {
        Command::new("fx").args(["usage", "--json"]).output().ok()
            .filter(|output| output.status.success())
            .and_then(|output| serde_json::from_slice(&output.stdout).ok())
            .map_or_else(Self::default, |report| Self::parse(&report))
    }

    fn parse(report: &Value) -> Self {
        let mut quota = Self::default();
        if report["source"] != "chatgpt" || report["status"] != "ready" { return quota; }
        let Some(limit) = report["codex"]["limits"].as_array()
            .and_then(|limits| limits.iter().find(|limit| limit["name"] == "codex")) else { return quota; };
        // レビュー枠や追加枠は混ぜず、期間の長さで契約の2つの枠を見分ける。
        for window in [&limit["primary"], &limit["secondary"]] {
            let Some(used) = window["used_percent"].as_f64().filter(|used| *used >= 0.0) else { continue; };
            let remaining = Some((100.0 - used).max(0.0).floor() as u8);
            match window["window_seconds"].as_u64() {
                Some(18_000) => quota.five_hours = remaining,
                Some(604_800) => quota.week = remaining,
                _ => {}
            }
        }
        quota
    }
}

#[test]
fn plan_quota_uses_only_main_codex_windows_and_reports_missing_data() {
    let mut report = json!({"source":"chatgpt", "status":"ready", "codex":{"limits":[
        {"name":"code review", "primary":{"window_seconds":18000,"used_percent":0}},
        {"name":"codex", "primary":{"window_seconds":604800,"used_percent":41},
         "secondary":{"window_seconds":18000,"used_percent":12.5}}
    ]}});
    assert_eq!(PlanQuota::parse(&report), PlanQuota { five_hours: Some(87), week: Some(59) });
    report["codex"]["limits"][1]["secondary"]["used_percent"] = json!(101);
    assert_eq!(PlanQuota::parse(&report).five_hours, Some(0));
    report["codex"]["limits"][1]["secondary"] = Value::Null;
    assert_eq!(PlanQuota::parse(&report), PlanQuota { five_hours: None, week: Some(59) });
    report["source"] = json!("ai_gateway");
    assert_eq!(PlanQuota::parse(&report), PlanQuota::default());
}

pub fn fork_session(source: &str) -> Result<String, Box<dyn Error>> {
    let output = Command::new("fx").args(["session", "fork", "--id", source, "--json"]).output()?;
    if !output.status.success() {
        let detail = if output.stderr.is_empty() { &output.stdout } else { &output.stderr };
        return Err(format!("fx session fork: {}", terminal_text(String::from_utf8_lossy(detail).trim())).into());
    }
    let response: Value = serde_json::from_slice(&output.stdout)?;
    if response["kind"] != "session_fork" || response["source_id"] != source {
        return Err("fx session fork の応答が不正です".into());
    }
    let id = response["fork_id"].as_str().filter(|id| !id.is_empty() && *id != source)
        .ok_or("分岐先のセッション ID がありません")?;
    if response["files_complete"] == false {
        return Err(format!("分岐 {} は一部のファイルを複製できませんでした。セッション一覧から確認できます", terminal_text(id)).into());
    }
    Ok(id.to_owned())
}

fn initialize(
    input: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    ) -> Result<Value, Box<dyn Error>> {

    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {}
        }
    });

    // ACP の標準入出力トランスポートでは、メッセージを改行で区切る。
    writeln!(input, "{request}")?;
    input.flush()?;

    let mut line = String::new();
    
    if reader.read_line(&mut line)? == 0 {
        return Err("fxが応答せずに終了しました".into());
    }

    let response: Value = serde_json::from_str(&line)?;

    if response["id"].as_u64() != Some(1)
        || response["result"]["protocolVersion"].as_u64() != Some(1) {
            return Err(format!("予期しない initialize 応答： {response}").into());
    }

    Ok(response["result"]["agentCapabilities"].clone())
}

fn current_cwd() -> Result<String, Box<dyn Error>> {
    Ok(std::env::current_dir()?.into_os_string().into_string()
        .map_err(|_| "現在のディレクトリをUTF-8に変換できない")?)
}

fn new_session_params(cwd: &str, capabilities: &Value, instructions: Option<&str>) -> Value {
    let mut params = json!({ "cwd": cwd, "mcpServers": [] });
    if capabilities["sessionCapabilities"]["systemPrompt"].is_object() && let Some(text) = instructions {
        params["systemPrompt"] = json!([{ "type": "text", "text": text }]);
    }
    params
}

#[test]
fn new_session_instructions_require_client_opt_in_and_server_support() {
    let supported = json!({ "sessionCapabilities": { "systemPrompt": {} } });
    let expected = json!({ "cwd": "/workspace", "mcpServers": [] });
    assert_eq!(new_session_params("/workspace", &supported, None), expected);
    assert_eq!(new_session_params("/workspace", &json!({}), Some("Note policy")), expected);
    let request = new_session_params("/workspace", &supported, Some("Note policy"));
    assert_eq!(request["systemPrompt"], json!([{ "type": "text", "text": "Note policy" }]));
}

fn session_request(
    input: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    id: u64,
    method: &str,
    params: Value,
    mut on_update: impl FnMut(&Value),
) -> Result<Value, Box<dyn Error>> {
    let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    writeln!(input, "{request}")?;
    input.flush()?;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Err(format!("fx が {method} に応答せず終了しました").into());
        }
        let frame: Value = serde_json::from_str(&line)?;
        if let Some(notification) = frame["method"].as_str() {
            if frame.get("id").is_some() {
                // セッション操作中は権限を承認せず、未対応の要求にエラーを返す。
                let reply = json!({ "jsonrpc": "2.0", "id": frame["id"], "error": {
                    "code": -32601, "message": "Request not supported during session setup"
                }});
                writeln!(input, "{reply}")?;
                input.flush()?;
            } else if notification == "session/update" {
                on_update(&frame["params"]);
            }
            continue;
        }
        if frame["id"].as_u64() != Some(id) {
            return Err(format!("{method} の応答 ID が一致しません").into());
        }
        if let Some(result) = frame.get("result").filter(|result| result.is_object()) {
            return Ok(result.clone());
        }
        return Err(format!("{method}: {}", frame["error"]["message"].as_str().unwrap_or("応答が不正です")).into());
    }
}

pub(crate) fn append_reply(reply: &mut String, text: &str, after_tool: &mut bool) -> Option<usize> {
    if text.is_empty() {
        return None;
    }
    let mut boundary = None;
    // 改行だけの断片では区切りを確定せず、次の本文までに届いた空行も数える。
    if *after_tool && !text.trim_matches(['\r', '\n']).is_empty() {
        *after_tool = false;
        let previous_end = reply.trim_end().len();
        if previous_end > 0 {
            let trailing = &reply[previous_end..];
            let leading = &text[..text.len() - text.trim_start().len()];
            let breaks = trailing.bytes().chain(leading.bytes()).filter(|&b| b == b'\n').count();
            for _ in breaks..2 {
                reply.push('\n');
            }
            boundary = Some(previous_end);
        }
    }
    reply.push_str(text);
    boundary.and_then(|end| reply[end..].find('\n').map(|line| end + line + 1))
}

fn replay_message(history: &mut Vec<HistoryMessage>, after_tool: &mut bool, session_id: &str, params: &Value) {
    if params["sessionId"].as_str() != Some(session_id) {
        return;
    }
    let update = &params["update"];
    let kind = update["sessionUpdate"].as_str();
    if kind == Some("tool_call") {
        *after_tool = true;
        return;
    }
    let role = match kind {
        Some("user_message_chunk") => Role::User,
        Some("agent_message_chunk") => Role::Agent,
        _ => return,
    };
    let content = &update["content"];
    let text = content["text"].as_str().filter(|text| !text.is_empty());
    if content["type"] != "image" && (content["type"] != "text" || text.is_none()) { return; }
    let id = update["messageId"].as_str();
    if !history.last().is_some_and(|last| last.role == role && last.message_id.as_deref() == id) {
        history.push(HistoryMessage {
            role, text: String::new(), markers: Vec::new(), attachments: Vec::new(), message_id: id.map(str::to_owned),
        });
        *after_tool = false;
    }
    let message = history.last_mut().unwrap();
    if content["type"] == "image" {
        if let Err(err) = append_image(&mut message.attachments, content) {
            message.text.push_str(&format!("\n[画像を復元できません: {err}]"));
        }
    } else if let Some(text) = text {
        if message.role == Role::Agent {
            message.markers.extend(append_reply(&mut message.text, text, after_tool));
        } else {
            message.text.push_str(text);
            *after_tool = false;
        }
    }
}

pub fn append_image(images: &mut Vec<Attachment>, content: &Value) -> io::Result<()> {
    let used: usize = images.iter().map(|image| image.size).sum();
    if images.len() >= MAX_ATTACHMENTS || used >= MAX_IMAGE_BYTES {
        return Err(io::Error::other("1発言あたりの画像上限を超えています"));
    }
    images.push(Attachment::from_acp(content, images.len() + 1, MAX_IMAGE_BYTES - used)?);
    Ok(())
}

#[test]
fn history_only_replays_messages_for_requested_session() {
    let mut history = Vec::new();
    let mut after_tool = false;
    for (id, kind, text) in [("other", "user_message_chunk", "x"), ("s", "user_message_chunk", "問"),
        ("s", "agent_message_chunk", "前"), ("s", "tool_call", ""), ("s", "tool_call", ""),
        ("s", "agent_message_chunk", "返"), ("s", "tool_call_update", ""), ("s", "agent_message_chunk", "答")] {
        replay_message(&mut history, &mut after_tool, "s", &json!({ "sessionId": id, "update": {
            "sessionUpdate": kind, "content": { "type": "text", "text": text }
        }}));
    }
    assert!(matches!(history.as_slice(), [user, agent] if user.role == Role::User && user.text == "問"
        && agent.role == Role::Agent && agent.text == "前\n\n返答" && agent.markers == ["前\n".len()]));
}

#[test]
fn replay_keeps_distinct_message_ids_and_images_without_text() {
    let mut history = Vec::new();
    let mut after_tool = false;
    for (id, content) in [("one", json!({"type":"text","text":"first"})),
        ("two", json!({"type":"image","mimeType":"image/png","data":"iVBORw0KGgoxMjM0"})),
        ("two", json!({"type":"text","text":"second"}))] {
        replay_message(&mut history, &mut after_tool, "s", &json!({"sessionId":"s", "update":{
            "sessionUpdate":"user_message_chunk", "messageId":id, "content":content,
        }}));
    }
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].text, "second");
    assert_eq!(history[1].attachments[0].name, "image-1.png");
}

#[test]
fn tool_boundary_does_not_duplicate_existing_line_breaks() {
    for (before, chunks, expected) in [
        ("前\n", &["後"][..], "前\n\n後"),
        ("前", &["\n後"][..], "前\n\n後"),
        ("", &["後"][..], "後"),
        ("前", &["後"][..], "前\n\n後"),
        ("前", &["\n", "\n", "後"][..], "前\n\n後"),
        ("前\r\n", &["\r\n後"][..], "前\r\n\r\n後"),
    ] {
        let mut reply = before.to_owned();
        let mut after_tool = true;
        append_reply(&mut reply, "", &mut after_tool);
        let markers: Vec<_> = chunks.iter().filter_map(|chunk| append_reply(&mut reply, chunk, &mut after_tool)).collect();
        let expected_marker = expected.find('\n').map(|at| at + 1);
        assert_eq!(markers, expected_marker.into_iter().collect::<Vec<_>>());
        append_reply(&mut reply, "続き", &mut after_tool);
        assert_eq!(reply, format!("{expected}続き"));
    }
}

fn send_prompt(
    input: &Arc<Mutex<ChildStdin>>,
    reader: &mut BufReader<ChildStdout>,
    session_id: &str,
    request_id: u64,
    message: &str,
    images: Vec<Value>,
    mut on_event: impl FnMut(PromptEvent<'_>) -> std::io::Result<()>,
    mut on_permission: impl FnMut(&PermissionRequest) -> std::io::Result<Option<usize>>,
) -> Result<bool, Box<dyn Error>> {
    
    let mut prompt = Vec::new();
    if images.is_empty() || !message.trim().is_empty() {
        prompt.push(json!({ "type": "text", "text": message }));
    }
    prompt.extend(images);
    let request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": prompt
        }
    });

    {
        let mut writer = lock_input(input)?;
        writeln!(writer, "{request}")?;
        writer.flush()?;
    }
    on_event(PromptEvent::Started(PromptCancel { input: Arc::clone(input), request_id }))?;

    loop {
        let mut line = String::new();

        if reader.read_line(&mut line)? == 0 {
            return Err("fxがsession/prompt完了前に終了".into());
        }

        let frame: Value = serde_json::from_str(&line)?;

        match frame["method"].as_str() {
            Some("session/update") if frame.get("id").is_none() => {
                let params = &frame["params"];
                let update = &params["update"];

                if params["sessionId"].as_str() != Some(session_id) {
                    continue;
                }
                match update["sessionUpdate"].as_str() {
                    Some("agent_message_chunk") if update["content"]["type"] == "text" => {
                        if let Some(text) = update["content"]["text"].as_str() {
                            on_event(PromptEvent::Text(text))?;
                        }
                    }
                    Some("agent_message_chunk") if update["content"]["type"] == "image" => {
                        on_event(PromptEvent::Image(&update["content"]))?;
                    }
                    Some("tool_call" | "tool_call_update") => {
                        if let Some(tool) = ToolUpdate::parse(update) {
                            on_event(PromptEvent::Tool(tool))?;
                        }
                    }
                    _ => {}
                }
            }

            Some("session/request_permission") => {
                let id = frame.get("id").filter(|id| id.is_string() || id.is_number())
                    .ok_or("権限要求に有効な id がありません")?;
                let params = &frame["params"];
                if params["sessionId"].as_str() != Some(session_id) {
                    return Err("別セッションの権限要求を受信しました".into());
                }

                let permission = PermissionRequest::parse(params);
                let decision = match &permission {
                    Some(permission) => on_permission(permission),
                    None => Ok(None),
                };
                let selected = match (&permission, &decision) {
                    (Some(permission), Ok(Some(index))) => permission.selected_id(*index),
                    _ => None,
                };
                let mut writer = lock_input(input)?;
                let outcome = if let Some(option_id) = selected {
                    json!({ "outcome": "selected", "optionId": option_id })
                } else {
                    // 明示的な選択がなければ、ACP の規約に沿ってターンを中止する。
                    cancel_prompt(&mut writer, request_id)?;
                    json!({ "outcome": "cancelled" })
                };
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "outcome": outcome }
                });
                writeln!(writer, "{reply}")?;
                writer.flush()?;
                decision?;
            }

            Some(_) if frame.get("id").is_none() => {
            }

            None if frame["id"].as_u64() == Some(request_id) => {
                if let Some(reason) = frame["result"]["stopReason"].as_str() {
                    return Ok(reason == "cancelled");
                }

                if let Some(message) = frame["error"]["message"].as_str() {
                    return Err(PromptRejected(terminal_text(message)).into());
                }
                return Err("session/prompt の応答が不正です".into());
            }

            _ => {
                return Err(format!("予期しないACPメッセージ: {frame}").into());
            }
        }
    }
}
