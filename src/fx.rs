use serde_json::{Value, json};
use std::error::Error;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub enum PromptEvent<'a> {
    Text(&'a str),
    PermissionRequired,
}

pub struct FxSession {
    child: Child,
    input: ChildStdin,
    reader: BufReader<ChildStdout>,
    session_id: String,
    next_request_id: u64,
}

impl FxSession {
    pub fn connect() -> Result<Self, Box<dyn Error>> {
        let fx_stderr = match std::env::var_os("AGENT_DESK_FX_LOG") {
            Some(path) => Stdio::from(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)?,
            ),

            None => Stdio::inherit(),
        };

        let mut child = Command::new("fx")
            .args(["acp", "--ask"])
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
            child,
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
        )
    }

    pub fn close(self) -> Result<(), Box<dyn Error>> {
        let Self { mut child, input, reader, .. } = self;
        drop(input);
        drop(reader);

        let status = child.wait()?;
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

                if params["sessionId"].as_str() == Some(session_id)
                    && update["sessionUpdate"].as_str() ==Some("agent_message_chunk")
                    && update["content"]["type"].as_str() == Some("text")
                {
                    if let Some(text) =update["content"]["text"].as_str() {
                        on_event(PromptEvent::Text(text))?;
                    }
                }
            }

            Some("session/request_permission") => {
                let id = frame.get("id").ok_or("権限要求にidなし")?;

                let cancel = json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": session_id }
                });

                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "outcome": {"outcome":"cancelled" } }
                });

                writeln!(input, "{cancel}")?;
                writeln!(input, "{reply}")?;
                input.flush()?;
                on_event(PromptEvent::PermissionRequired)?;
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
