use crate::Role;
use crate::backend::{
    Abort, AgentBackend, BackendResult, Capabilities, Events, HistoryMessage, ModelOptions,
    Permissions, PromptCancel, PromptEvent, PromptRejected, Provider, SessionHistory, ToolUpdate,
};
use serde_json::{Value, json};
use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

pub fn connect(target: Option<String>) -> BackendResult<(Box<dyn AgentBackend>, SessionHistory)> {
    let cwd = std::env::current_dir()?;
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".local/state"))
        })
        .ok_or("Pi の保存先を決定できません")?;
    let dir = session_dir(&state, &cwd)?;
    let (pi, history) = Pi::start(Command::new("pi"), &dir, &cwd, target.as_deref())?;
    Ok((Box::new(pi), history))
}

#[cfg(unix)]
fn session_dir(state: &Path, cwd: &Path) -> BackendResult<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let mut hash = DefaultHasher::new();
    cwd.hash(&mut hash);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state)?;
    let mut dir = state.canonicalize()?;
    for component in [
        "agent-desk",
        "pi-sessions",
        &format!("{:016x}", hash.finish()),
    ] {
        dir.push(component);
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            result => result?,
        }
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() || meta.permissions().mode() & 0o022 != 0 {
            return Err("Pi の保存先が安全なディレクトリではありません".into());
        }
    }
    if dir.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err("Pi の保存先の権限を 0700 にしてください".into());
    }
    Ok(dir)
}

#[cfg(not(unix))]
fn session_dir(_: &Path, _: &Path) -> BackendResult<PathBuf> {
    Err("この環境では Pi の履歴を非公開で保存できません".into())
}

fn session_file(dir: &Path, cwd: &Path, id: &str) -> BackendResult<PathBuf> {
    Provider::split(&Provider::Pi.key(id))?;
    let mut found = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file()
            || entry.path().extension().is_none_or(|ext| ext != "jsonl")
        {
            continue;
        }
        // Pi の部分一致検索や別ディレクトリからのフォークを避け、ヘッダーを正とする。
        let mut line = Vec::new();
        BufReader::new(fs::File::open(entry.path())?)
            .take(16384)
            .read_until(b'\n', &mut line)?;
        let Ok(header) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if header["type"] != "session" || header["id"] != id {
            continue;
        }
        if header["cwd"].as_str().map(Path::new) != Some(cwd) || found.is_some() {
            return Err("Pi の会話と作業ディレクトリを一意に確認できません".into());
        }
        found = Some(entry.path());
    }
    found.ok_or_else(|| "この作業ディレクトリに保存された Pi の会話がありません".into())
}

fn history_message(message: &Value) -> Option<HistoryMessage> {
    let role = match message["role"].as_str()? {
        "user" => Role::User,
        "assistant" => Role::Agent,
        _ => return None,
    };
    let text = match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect(),
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    Some(HistoryMessage {
        role,
        text,
        markers: vec![],
        attachments: vec![],
        message_id: None,
    })
}

struct Pi {
    child: Arc<Mutex<Child>>,
    input: Arc<Mutex<Option<ChildStdin>>>,
    output: mpsc::Receiver<io::Result<String>>,
    id: String,
    sequence: u64,
}

fn send(input: &Mutex<Option<ChildStdin>>, command: Value) -> io::Result<()> {
    let mut input = input
        .lock()
        .map_err(|_| io::Error::other("Pi に送信できません"))?;
    let pipe = input
        .as_mut()
        .ok_or_else(|| io::Error::other("Pi の入力は閉じています"))?;
    writeln!(pipe, "{command}")?;
    pipe.flush()
}

impl Pi {
    fn start(
        mut command: Command,
        dir: &Path,
        cwd: &Path,
        target: Option<&str>,
    ) -> BackendResult<(Self, SessionHistory)> {
        command.arg("--session-dir").arg(dir);
        let file = target.map(|id| session_file(dir, cwd, id)).transpose()?;
        if let Some(path) = &file {
            command.arg("--session").arg(path);
        }
        // RPC のツール通知は事前承認ではないため、実行経路を起動時に無効にする。
        let mut child = command
            .args([
                "--mode",
                "rpc",
                "--exclude-tools",
                "*",
                "--no-tools",
                "--no-extensions",
                "--no-mcp",
                "--no-approve",
                "--no-skills",
                "--no-prompt-templates",
                "--no-context-files",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("Pi を起動できません: {err}"))?;
        let reader = BufReader::new(child.stdout.take().unwrap());
        let input = Arc::new(Mutex::new(child.stdin.take()));
        let (tx, output) = mpsc::sync_channel(32);
        let mut pi = Self {
            child: Arc::new(Mutex::new(child)),
            input,
            output,
            id: String::new(),
            sequence: 0,
        };
        std::thread::spawn(move || {
            for line in reader.lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let state = pi.query("state", "get_state")?;
        let id = state["sessionId"]
            .as_str()
            .ok_or("Pi のセッション ID がありません")?;
        Provider::split(&Provider::Pi.key(id))?;
        let path = state["sessionFile"]
            .as_str()
            .map(Path::new)
            .ok_or("Pi が会話を保存できません")?;
        if path.parent() != Some(dir)
            || path.extension().is_none_or(|ext| ext != "jsonl")
            || target.is_some_and(|expected| id != expected)
            || file.as_deref().is_some_and(|expected| path != expected)
        {
            return Err("Pi のセッション ID または保存先が一致しません".into());
        }
        // 新規セッションのファイルは最初の応答まで作成されないことがある。
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => (),
            Err(e) if target.is_none() && e.kind() == io::ErrorKind::NotFound => (),
            _ => return Err("Pi の保存先が通常ファイルではありません".into()),
        }
        let mut history = SessionHistory {
            model: state["model"]["id"].as_str().map(|id| ModelOptions {
                current: id.to_owned(),
                choices: vec![],
            }),
            ..SessionHistory::default()
        };
        if target.is_some() {
            let data = pi.query("history", "get_messages")?;
            history.messages = data["messages"]
                .as_array()
                .ok_or("Pi の会話履歴が不正です")?
                .iter()
                .filter_map(history_message)
                .collect();
        }
        pi.id = id.to_owned();
        Ok((pi, history))
    }

    fn query(&self, id: &str, command: &str) -> BackendResult<Value> {
        send(&self.input, json!({"id":id, "type":command}))?;
        loop {
            let mut frame = self.read()?;
            if frame["type"] != "response" {
                continue;
            }
            if frame["id"] != id || frame["command"] != command || frame["success"] != true {
                return Err(format!("Pi の {command} に失敗しました").into());
            }
            return Ok(frame["data"].take());
        }
    }

    fn read(&self) -> BackendResult<Value> {
        let line = if self.id.is_empty() {
            match self.output.recv_timeout(Duration::from_secs(15)) {
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err("Pi の起動がタイムアウトしました".into());
                }
                result => result.ok(),
            }
        } else {
            self.output.recv().ok()
        };
        let line = line.ok_or("Pi が RPC 応答の完了前に終了しました")??;
        let frame: Value = serde_json::from_str(&line)?;
        match frame["type"].as_str() {
            Some("extension_ui_request") => {
                Err("Pi の拡張機能からの要求には対応していません".into())
            }
            Some(_) => Ok(frame),
            None => Err("Pi の RPC 応答が不正です".into()),
        }
    }
}

impl AgentBackend for Pi {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: true,
            ..Capabilities::default()
        }
    }

    fn prompt(
        &mut self,
        message: &str,
        images: Vec<Value>,
        on_event: &mut Events<'_>,
        _: &mut Permissions<'_>,
    ) -> BackendResult<bool> {
        if !images.is_empty() {
            return Err(
                PromptRejected::BeforeTurn("Pi は画像添付に対応していません".into()).into(),
            );
        }
        self.sequence += 1;
        let id = self.sequence.to_string();
        let abort_id = format!("abort-{id}");
        send(
            &self.input,
            json!({"id":id, "type":"prompt", "message":message}),
        )?;
        // abort はセッション全体に作用するので、古い中止ハンドルを次のターンに持ち越さない。
        let cancel = Arc::new(Mutex::new(Some((self.input.clone(), abort_id.clone()))));
        let handle = Arc::downgrade(&cancel);
        on_event(PromptEvent::Started(PromptCancel(Box::new(move || {
            if let Some(cancel) = handle.upgrade()
                && let Some((input, id)) = cancel.lock().unwrap().take()
            {
                send(&input, json!({"id":id, "type":"abort"}))?;
            }
            Ok(())
        }))))?;

        let mut accepted = false;
        let mut settled = None;
        let mut aborted = false;
        let mut failure = None;
        loop {
            let frame = self.read()?;
            match frame["type"].as_str() {
                Some("response") if frame["id"] == id && frame["command"] == "prompt" => {
                    match frame["success"].as_bool() {
                        Some(false) => {
                            return Err(PromptRejected::BeforeTurn(
                                crate::backend::failure_hint(
                                    frame["error"].as_str().unwrap_or_default(),
                                )
                                .unwrap_or("Pi が入力を受け付けませんでした")
                                .into(),
                            )
                            .into());
                        }
                        Some(true) => accepted = true,
                        None => return Err("Pi の prompt 応答が不正です".into()),
                    }
                    if frame["data"]["disposition"] == "handled" {
                        settled = Some(false);
                    }
                }
                Some("response") if frame["id"] == abort_id && frame["command"] == "abort" => {
                    if frame["success"] != true {
                        return Err("Pi の中止に失敗しました".into());
                    }
                    aborted = true;
                }
                Some("response") if frame["command"] == "parse" => {
                    return Err("Pi が RPC 要求を解析できませんでした".into());
                }
                Some("message_update") => {
                    let event = &frame["assistantMessageEvent"];
                    if event["type"] == "text_delta"
                        && let Some(text) = event["delta"].as_str()
                    {
                        on_event(PromptEvent::Text(text))?;
                    }
                }
                Some("message_end") if frame["message"]["role"] == "assistant" => {
                    failure = match frame["message"]["stopReason"].as_str() {
                        Some("error") => Some(
                            crate::backend::failure_hint(
                                frame["message"]["errorMessage"]
                                    .as_str()
                                    .unwrap_or_default(),
                            )
                            .unwrap_or(
                                "Pi の応答に失敗しました。Pi のモデルと認証設定を確認してください",
                            ),
                        ),
                        Some("length") => Some("出力トークン上限で応答が中断されました"),
                        _ => None,
                    };
                }
                Some(
                    kind
                    @ ("tool_execution_start" | "tool_execution_update" | "tool_execution_end"),
                ) => {
                    let status = match kind {
                        "tool_execution_end" if frame["isError"] == true => "failed",
                        "tool_execution_end" => "completed",
                        _ => "in_progress",
                    };
                    on_event(PromptEvent::Tool(ToolUpdate {
                        id: frame["toolCallId"]
                            .as_str()
                            .ok_or("Pi のツール ID がありません")?
                            .to_owned(),
                        starts_call: kind == "tool_execution_start",
                        title: frame["toolName"]
                            .as_str()
                            .map(crate::backend::terminal_text),
                        target: None,
                        kind: None,
                        status: Some(status.into()),
                    }))?;
                }
                // agent_end の後も Pi は自動再試行することがある。
                Some("agent_settled") => settled = Some(frame["aborted"] == true),
                _ => {}
            }
            if accepted && let Some(cancelled) = settled {
                let mut pending = cancel.lock().unwrap();
                if pending.is_none() && !aborted {
                    continue;
                }
                pending.take();
                if let Some(reason) = failure
                    && !cancelled
                {
                    return Err(PromptRejected::AfterStart(reason.into()).into());
                }
                return Ok(cancelled);
            }
        }
    }

    fn abort_handle(&self) -> Abort {
        let child = self.child.clone();
        Box::new(move || child.lock().unwrap().kill())
    }

    fn close(self: Box<Self>) -> BackendResult<()> {
        self.input.lock().unwrap().take();
        for _ in 0..100 {
            if let Some(status) = self.child.lock().unwrap().try_wait()? {
                if !status.success() {
                    return Err(format!("Pi が異常終了しました: {status}").into());
                }
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("Pi が終了しないため強制終了しました".into())
    }
}

impl Drop for Pi {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(script: &str) -> Pi {
        let mut command = Command::new("sh");
        command.args(["-ec", &format!(r#"
            case " $* " in *' --exclude-tools * '*) ;; *) exit 9 ;; esac
            for arg in --session-dir --no-tools --no-extensions --no-mcp --no-approve --no-skills --no-prompt-templates --no-context-files; do
                case " $* " in *" $arg "*) ;; *) exit 10 ;; esac
            done
            IFS= read -r state
            case "$state" in *get_state*) ;; *) exit 11 ;; esac
            echo '{{"type":"response","command":"get_state","id":"state","success":true,"data":{{"sessionId":"pi-123","sessionFile":"/mock/test.jsonl"}}}}'
            {script}
        "#), "mock-pi"]);
        Pi::start(command, Path::new("/mock"), Path::new("/project"), None)
            .unwrap()
            .0
    }

    #[cfg(unix)]
    #[test]
    fn resume_checks_exact_file_and_reads_messages_without_a_prompt() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = std::env::temp_dir().join(format!(
            "agent-desk-pi-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let cwd = Path::new("/project");
        let dir = session_dir(&root, cwd).unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        let path = dir.join("2026-01-01_pi-123.jsonl");
        fs::write(
            &path,
            r#"{"type":"session","id":"pi-123","cwd":"/project"}"#,
        )
        .unwrap();
        assert!(session_file(&dir, cwd, "pi-12").is_err());
        assert!(session_file(&dir, cwd, "../pi-123").is_err());
        assert!(session_file(&dir, Path::new("/other"), "pi-123").is_err());
        fs::write(dir.join("broken.jsonl"), [0xff]).unwrap();
        symlink(&path, dir.join("alias.jsonl")).unwrap();
        let state = json!({"type":"response","command":"get_state","id":"state","success":true,
            "data":{"sessionId":"pi-123","sessionFile":path,"model":{"id":"test"}}});
        let mut command = Command::new("sh");
        command.env("EXPECTED", &path).env("STATE",state.to_string()).args(["-ec",r#"
            test "$3" = --session && test "$4" = "$EXPECTED" || exit 15
            IFS= read -r state
            printf '%s\n' "$STATE"
            IFS= read -r messages
            case "$messages" in *get_messages*) ;; *) exit 16 ;; esac
            echo '{"type":"response","command":"get_messages","id":"history","success":true,"data":{"messages":[{"role":"user","content":"hello"},{"role":"assistant","content":[{"type":"thinking","thinking":"secret"},{"type":"text","text":"answer"}]}]}}'
        "#, "mock-pi"]);
        let (pi, history) = Pi::start(command, &dir, cwd, Some("pi-123")).unwrap();
        Box::new(pi).close().unwrap();
        fs::copy(&path, dir.join("duplicate.jsonl")).unwrap();
        assert!(session_file(&dir, cwd, "pi-123").is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(session_dir(&root, cwd).is_err());
        fs::remove_dir_all(root).unwrap();
        assert_eq!(history.model.unwrap().current, "test");
        assert_eq!(history.messages.len(), 2);
        assert_eq!(history.messages[0].text, "hello");
        assert_eq!(history.messages[1].text, "answer");
    }

    #[test]
    fn multiple_turns_correlate_responses_and_wait_for_settled() {
        let mut pi = fake(
            r#"
            IFS= read -r first
            case "$first" in *'"id":"1"'*'"message":"one"'*) ;; *) exit 12 ;; esac
            echo '{"type":"response","command":"prompt","id":"other","success":false}'
            echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"A"}}'
            echo '{"type":"agent_end","willRetry":true}'
            echo '{"type":"tool_execution_start","toolName":"read","toolCallId":"a"}'
            echo '{"type":"tool_execution_end","toolName":"read","toolCallId":"a","isError":true}'
            echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"B"}}'
            echo '{"type":"agent_settled","aborted":false}'
            echo '{"type":"response","command":"prompt","id":"1","success":true,"data":{"disposition":"started"}}'
            IFS= read -r second
            case "$second" in *'"id":"2"'*'"message":"two"'*) ;; *) exit 13 ;; esac
            echo '{"type":"response","command":"prompt","id":"2","success":true,"data":{"disposition":"handled"}}'
        "#,
        );
        assert_eq!(pi.id(), "pi-123");
        assert!(pi.capabilities().resume);
        let mut text = String::new();
        let mut tools = Vec::new();
        let mut stale = None;
        assert!(
            !pi.prompt(
                "one",
                vec![],
                &mut |event| {
                    match event {
                        PromptEvent::Started(cancel) => stale = Some(cancel),
                        PromptEvent::Text(delta) => text.push_str(delta),
                        PromptEvent::Tool(tool) => tools.push(tool.status.unwrap()),
                        _ => panic!(),
                    }
                    Ok(())
                },
                &mut |_| panic!()
            )
            .unwrap()
        );
        stale.unwrap().send().unwrap();
        assert_eq!(text, "AB");
        assert_eq!(tools, ["in_progress", "failed"]);
        assert!(
            !pi.prompt("two", vec![], &mut |_| Ok(()), &mut |_| panic!())
                .unwrap()
        );
        Box::new(pi).close().unwrap();
    }

    #[test]
    fn cancel_waits_for_abort_and_keeps_session() {
        let mut pi = fake(
            r#"
            IFS= read -r prompt
            echo '{"type":"response","command":"prompt","id":"1","success":true}'
            IFS= read -r abort
            case "$abort" in *'"id":"abort-1"'*'"type":"abort"'*) ;; *) exit 14 ;; esac
            echo '{"type":"agent_settled","aborted":true}'
            echo '{"type":"response","command":"abort","id":"abort-1","success":true}'
            IFS= read -r prompt
            echo '{"type":"response","command":"prompt","id":"2","success":true}'
            echo '{"type":"agent_settled","aborted":false}'
        "#,
        );
        assert!(
            pi.prompt(
                "one",
                vec![],
                &mut |event| {
                    if let PromptEvent::Started(cancel) = event {
                        cancel.send()?;
                    }
                    Ok(())
                },
                &mut |_| panic!()
            )
            .unwrap()
        );
        assert!(
            !pi.prompt("two", vec![], &mut |_| Ok(()), &mut |_| panic!())
                .unwrap()
        );
        Box::new(pi).close().unwrap();
    }

    #[test]
    fn rejects_unexpected_session_path_before_sending_a_prompt() {
        let mut command = Command::new("sh");
        command.args(["-ec", r#"
            IFS= read -r state
            echo '{"type":"response","command":"get_state","id":"state","success":true,"data":{"sessionId":"pi-123","sessionFile":"/other/test.jsonl"}}'
        "#, "mock-pi"]);
        let error = Pi::start(command, Path::new("/mock"), Path::new("/project"), None)
            .err()
            .unwrap();
        assert!(error.to_string().contains("保存先"));
    }

    #[test]
    fn rejects_images_locally_and_never_approves_extension_requests() {
        let mut pi = fake(
            r#"
            IFS= read -r prompt
            case "$prompt" in *'"message":"text"'*) ;; *) exit 17 ;; esac
            echo '{"type":"extension_ui_request","id":"ui","method":"confirm","message":"secret"}'
            if IFS= read -r reply; then exit 18; fi
        "#,
        );
        let error = pi
            .prompt(
                "image",
                vec![json!({})],
                &mut |_| panic!(),
                &mut |_| panic!(),
            )
            .unwrap_err();
        assert!(error.is::<PromptRejected>());
        let error = pi
            .prompt("text", vec![], &mut |_| Ok(()), &mut |_| panic!())
            .unwrap_err();
        assert!(error.to_string().contains("拡張機能"));
        assert!(!error.to_string().contains("secret"));
        Box::new(pi).close().unwrap();
    }

    #[test]
    fn abnormal_exit_is_not_a_completed_prompt() {
        let mut pi = fake("IFS= read -r prompt; exit 42");
        let error = pi
            .prompt("one", vec![], &mut |_| Ok(()), &mut |_| panic!())
            .unwrap_err();
        assert!(error.to_string().contains("終了"));
        assert!(Box::new(pi).close().is_err());
    }

    #[test]
    fn provider_error_is_recoverable_without_echoing_sensitive_data() {
        let mut pi = fake(
            r#"
            IFS= read -r prompt
            echo '{"type":"response","command":"prompt","id":"1","success":true}'
            echo '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"context_length_exceeded secret"}}'
            echo '{"type":"agent_settled","aborted":false}'
        "#,
        );
        let error = pi
            .prompt("one", vec![], &mut |_| Ok(()), &mut |_| panic!())
            .unwrap_err();
        assert!(error.is::<PromptRejected>());
        assert!(error.to_string().contains("コンテキスト"));
        assert!(!error.to_string().contains("secret"));
    }
}
