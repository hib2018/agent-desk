use serde_json::{Value, json};
use std::error::Error;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

pub enum PromptEvent<'a> {
    Text(&'a str),
    Tool(ToolUpdate),
}

pub struct ToolUpdate {
    pub id: String,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
}

impl ToolUpdate {
    fn parse(update: &Value) -> Option<Self> {
        let id = update["toolCallId"].as_str().filter(|id| !id.is_empty())?;
        let field = |key: &str| update[key].as_str().filter(|s| !s.is_empty()).map(terminal_text);
        Some(Self {
            id: id.to_owned(),
            title: field("title"),
            kind: field("kind"),
            status: field("status"),
        })
    }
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

pub struct FxSession {
    child: Arc<Mutex<Child>>,
    input: ChildStdin,
    reader: BufReader<ChildStdout>,
    session_id: String,
    next_request_id: u64,
}

impl FxSession {
    pub fn connect(log: Option<std::fs::File>) -> Result<Self, Box<dyn Error>> {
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

        let session_id = match initialize(&mut input, &mut reader)
            .and_then(|()| new_session(&mut input, &mut reader))
        {
            Ok(id) => id,
            
            Err(error) => {
                drop(input);
                drop(reader);
                let _ = child.wait();
                return Err(error);
            }
        };

        Ok(Self {
            child: Arc::new(Mutex::new(child)),
            input,
            reader,
            session_id,
            // 初期化とセッション作成で使った要求 ID 1 と 2 は再利用しない。
            next_request_id: 3,
        })
    }

    pub fn prompt(
        &mut self,
        message: &str,
        on_event: impl FnMut(PromptEvent<'_>) -> std::io::Result<()>,
        on_permission: impl FnMut(&PermissionRequest) -> std::io::Result<Option<usize>>,
    ) -> Result<(), Box<dyn Error>> {
        
        let request_id = self.next_request_id;
        self.next_request_id += 1;

        send_prompt(
            &mut self.input,
            &mut self.reader,
            &self.session_id,
            request_id,
            message,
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

fn initialize(
    input: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    ) -> Result<(), Box<dyn Error>> {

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

    Ok(())
}

fn new_session(
    input: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
) -> Result<String, Box<dyn Error>> {
    
    let cwd = std::env::current_dir()?;
    let cwd = cwd.to_str().ok_or("現在のディレクトリをUTF-8に変換できない")?;

    let request = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {
            "cwd": cwd,
            "mcpServers": []
        }
    });

    writeln!(input,"{request}")?;
    
    input.flush()?;

    // セッション作成の応答より先に、通知が届くことがある。
    loop {
        let mut line = String::new();

        if reader.read_line(&mut line)? == 0 {
            return Err("fxが session/new に応答せず終了しました".into());
        }

        let message: Value = serde_json::from_str(&line)?;

        if message["method"].is_string() && message.get("id").is_none() {
            continue;
        }

        if message ["id"].as_u64() != Some(2) || message.get("method").is_some() {
            return Err(format!("予期しない ACPメッセージ: {message}").into());
        }

        return match message["result"]["sessionId"].as_str() {
            Some(id) => Ok(id.to_owned()),
            None => Err(format!("session/new でセッションを作成できませんでした: {message}").into()),
        };
    }

}

fn send_prompt(
    input: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    session_id: &str,
    request_id: u64,
    message: &str,
    mut on_event: impl FnMut(PromptEvent<'_>) -> std::io::Result<()>,
    mut on_permission: impl FnMut(&PermissionRequest) -> std::io::Result<Option<usize>>,
) -> Result<(), Box<dyn Error>> {
    
    let request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": message }]
        }
    });

    writeln!(input, "{request}")?;
    input.flush()?;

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
                let outcome = if let Some(option_id) = selected {
                    json!({ "outcome": "selected", "optionId": option_id })
                } else {
                    // 明示的な選択がなければ、ACP の規約に沿ってターンを中止する。
                    let cancel = json!({
                        "jsonrpc": "2.0",
                        "method": "session/cancel",
                        "params": { "sessionId": session_id }
                    });
                    writeln!(input, "{cancel}")?;
                    json!({ "outcome": "cancelled" })
                };
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "outcome": outcome }
                });
                writeln!(input, "{reply}")?;
                input.flush()?;
                decision?;
            }

            Some(_) if frame.get("id").is_none() => {
            }

            None if frame["id"].as_u64() == Some(request_id) => {
                if frame["result"]["stopReason"].is_string() {
                    return Ok(());
                }

                return Err(format!("session/promptが失敗しました: {frame}").into());
            }

            _ => {
                return Err(format!("予期しないACPメッセージ: {frame}").into());
            }
        }
    }
}
