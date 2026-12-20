use crate::backend::{
    Abort, AgentBackend, BackendResult, Capabilities, Events, Permissions, PromptCancel,
    PromptEvent, PromptRejected, SessionHistory, ToolUpdate, terminal_text,
};
use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

pub fn connect(target: Option<String>) -> BackendResult<(Box<dyn AgentBackend>, SessionHistory)> {
    if target.is_some() {
        return Err("Sakana Code は単発実行のみで、会話を再開できません".into());
    }
    if !cfg!(unix) {
        return Err("Sakana Code の実行には macOS または Linux が必要です".into());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let id = format!("one-shot-{}-{stamp}", std::process::id());
    Ok((
        Box::new(Sakana {
            id,
            ..Default::default()
        }),
        SessionHistory::default(),
    ))
}

#[derive(Default)]
struct Sakana {
    id: String,
    run: Arc<Mutex<Run>>,
}

#[derive(Default)]
struct Run {
    sequence: u64,
    pid: Option<u32>,
    closed: bool,
}

impl Run {
    // PID の再利用を避けるため、終了確認とグループへの送信を同じロックで守る。
    fn stop(&mut self) -> io::Result<()> {
        if let Some(pid) = self.pid {
            if !Command::new("/bin/kill")
                .args(["-KILL", &format!("-{pid}")])
                .stderr(Stdio::null())
                .status()?
                .success()
            {
                return Err(io::Error::other("Sakana Code を中止できません"));
            }
            self.pid = None;
        }
        Ok(())
    }
}

impl AgentBackend for Sakana {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn prompt(
        &mut self,
        message: &str,
        images: Vec<Value>,
        on_event: &mut Events<'_>,
        _: &mut Permissions<'_>,
    ) -> BackendResult<bool> {
        if !images.is_empty() {
            return Err(PromptRejected::BeforeTurn(
                "Sakana Code は画像添付に対応していません".into(),
            )
            .into());
        }
        self.exec(Command::new("sakana"), message, on_event)
    }

    fn abort_handle(&self) -> Abort {
        let run = self.run.clone();
        Box::new(move || {
            let mut run = run.lock().unwrap();
            run.closed = true;
            run.stop()
        })
    }

    fn close(self: Box<Self>) -> BackendResult<()> {
        self.abort_handle()()?;
        Ok(())
    }
}

impl Sakana {
    fn exec(
        &self,
        mut command: Command,
        message: &str,
        emit: &mut Events<'_>,
    ) -> BackendResult<bool> {
        let mut run = self.run.lock().unwrap();
        if run.closed {
            return Ok(true);
        }
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command
            .args([
                "exec",
                "--json",
                "--permission-mode",
                "read-only",
                "--deny-network",
                "--no-web-search",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                PromptRejected::BeforeTurn(format!(
                    "Sakana Code を起動できません。sakana の導入と PATH を確認してください: {e}"
                ))
            })?;
        run.pid = Some(child.id());
        run.sequence += 1;
        let sequence = run.sequence;
        drop(run);

        let active = self.run.clone();
        let cancel = PromptCancel(Box::new(move || {
            let mut run = active.lock().unwrap();
            if run.sequence == sequence {
                run.stop()?;
            }
            Ok(())
        }));
        // 認証情報を含み得る診断は表示せず、先頭だけを分類に使う。
        let mut stderr = child.stderr.take().unwrap();
        let diagnostics = thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.by_ref().take(8192).read_to_end(&mut bytes);
            let _ = io::copy(&mut stderr, &mut io::sink());
            bytes
        });
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let result = (|| -> BackendResult<_> {
            emit(PromptEvent::Started(cancel))?;
            let sent = stdin.write_all(message.as_bytes());
            drop(stdin);
            let outcome = events(BufReader::new(stdout), sequence, emit)?;
            if outcome == Outcome::Completed {
                sent?;
            }
            Ok(outcome)
        })();
        let mut cleanup = false;
        let (status, cancelled) = loop {
            let mut run = self.run.lock().unwrap();
            if result.is_err() && run.pid.is_some() {
                cleanup = true;
                if run.stop().is_err() {
                    let _ = child.kill();
                }
            }
            if let Some(status) = child.try_wait()? {
                let cancelled = !cleanup && run.pid.is_none();
                run.pid = None;
                break (status, cancelled);
            }
            drop(run);
            thread::sleep(Duration::from_millis(10));
        };
        let bytes = diagnostics.join().unwrap_or_default();
        // 中止時には最後の JSON 行が途中で切れることがある。
        if cancelled {
            return Ok(true);
        }
        match result? {
            Outcome::Completed if status.success() => Ok(false),
            Outcome::Interrupted => Ok(true),
            Outcome::Failed(reason) => Err(PromptRejected::AfterStart(reason.into()).into()),
            _ => Err(
                PromptRejected::AfterStart(failure(&String::from_utf8_lossy(&bytes)).into()).into(),
            ),
        }
    }
}

#[derive(PartialEq)]
enum Outcome {
    Missing,
    Completed,
    Interrupted,
    Failed(&'static str),
}

fn failure(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if [
        "insufficient credit",
        "insufficient_quota",
        "insufficient funds",
        "balance",
        "out of credits",
        "payment required",
        "402",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        "Sakana Code の残高・請求設定を確認してください"
    } else if [
        "unauthorized",
        "authentication",
        "api key",
        "api_key",
        "sakana login",
        "401",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        "Sakana Code の認証を確認してください（sakana login）"
    } else {
        crate::backend::failure_hint(message)
            .unwrap_or("Sakana Code の実行に失敗しました。CLI のバージョンと設定を確認してください")
    }
}

fn events(reader: impl BufRead, sequence: u64, emit: &mut Events<'_>) -> BackendResult<Outcome> {
    let mut outcome = Outcome::Missing;
    let invalid = || PromptRejected::AfterStart("Sakana Code の JSONL 応答が不正です".into());
    for line in reader.lines() {
        let frame: Value = serde_json::from_str(&line?).map_err(|_| invalid())?;
        let item = &frame["item"];
        match frame["type"].as_str().ok_or_else(invalid)? {
            "item.completed" if item["type"] == "agent_message" => {
                emit(PromptEvent::Text(
                    item["text"].as_str().ok_or_else(invalid)?,
                ))?;
            }
            kind @ ("item.started" | "item.completed")
                if item["type"] == "command_execution" || item["type"] == "web_search" =>
            {
                let search = item["type"] == "web_search";
                let id = item["id"].as_str().ok_or_else(invalid)?;
                emit(PromptEvent::Tool(ToolUpdate {
                    id: format!("{sequence}:{id}"),
                    starts_call: search || kind == "item.started",
                    title: item[if search { "query" } else { "command" }]
                        .as_str()
                        .map(terminal_text),
                    target: None,
                    kind: item["type"].as_str().map(str::to_owned),
                    status: item["status"].as_str().map(str::to_owned),
                }))?;
            }
            "turn.completed" => outcome = Outcome::Completed,
            "turn.failed" => {
                let message = frame["error"]["message"].as_str().unwrap_or_default();
                outcome = if message == "interrupted" {
                    Outcome::Interrupted
                } else {
                    Outcome::Failed(failure(message))
                };
            }
            _ => {}
        }
    }
    Ok(outcome)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn fake(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-ec", script, "fake-sakana"]);
        cmd
    }

    #[test]
    fn one_shot_stdin_and_json_events() {
        let cmd = fake(
            r#"
            test "$*" = 'exec --json --permission-mode read-only --deny-network --no-web-search -'
            test "$(cat)" = 'first
--yolo'
            printf '%s\n' '{"type":"thread.started","thread_id":"ignored"}' \
              '{"type":"turn.started"}' \
              '{"type":"item.started","item":{"id":"i","type":"command_execution","command":"ls","status":"in_progress"}}' \
              '{"type":"item.completed","item":{"id":"i","type":"command_execution","command":"ls","status":"completed"}}' \
              '{"type":"item.completed","item":{"type":"agent_message","text":"返答"}}' \
              '{"type":"turn.completed"}'
        "#,
        );
        let mut tools = vec![];
        let mut text = String::new();
        let cancelled = Sakana::default()
            .exec(cmd, "first\n--yolo", &mut |event| {
                match event {
                    PromptEvent::Text(s) => text.push_str(s),
                    PromptEvent::Tool(tool) => tools.push(tool),
                    PromptEvent::Started(_) => (),
                    PromptEvent::Image(_) => panic!(),
                }
                Ok(())
            })
            .unwrap();
        assert!(!cancelled);
        assert_eq!(text, "返答");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].id, tools[1].id);
        assert!(tools[0].starts_call && !tools[1].starts_call);
        assert_eq!(tools[0].title.as_deref(), Some("ls"));
        assert_eq!(tools[1].status.as_deref(), Some("completed"));
    }

    #[test]
    fn errors_are_classified_without_leaking_diagnostics() {
        for (cmd, hint) in [
            (Command::new("/dev/null/not-installed"), "PATH"),
            (
                fake("echo '401 unauthorized secret' >&2; exit 1"),
                "sakana login",
            ),
            (
                fake(
                    r#"echo '{"type":"turn.failed","error":{"message":"insufficient credits secret"}}'; exit 1"#,
                ),
                "残高",
            ),
            (fake("echo 'secret'"), "JSONL"),
            (
                fake("echo 'Network is unreachable secret' >&2; exit 1"),
                "通信",
            ),
            (fake("exit 0"), "失敗"),
            (fake(r#"echo '{"type":"turn.completed"}'; exit 1"#), "失敗"),
        ] {
            let err = Sakana::default()
                .exec(cmd, "hello", &mut |_| Ok(()))
                .unwrap_err();
            assert!(err.is::<PromptRejected>());
            assert!(err.to_string().contains(hint), "{err}");
            assert!(!err.to_string().contains("secret"));
        }
    }

    #[test]
    fn cancel_stops_group_and_reaps_cli() {
        let cmd = fake(
            r#"
            sleep 10 &
            printf '{"type":"item.completed","item":{"type":"agent_message","text":"%s"}}\n{' "$$"
            wait
        "#,
        );
        let mut cancel = None;
        let mut pid = String::new();
        let start = std::time::Instant::now();
        let cancelled = Sakana::default()
            .exec(cmd, "hello", &mut |event| {
                match event {
                    PromptEvent::Started(handle) => cancel = Some(handle),
                    PromptEvent::Text(text) => {
                        pid = text.to_owned();
                        cancel.take().unwrap().send()?;
                    }
                    _ => (),
                }
                Ok(())
            })
            .unwrap();
        assert!(cancelled);
        // 孫プロセスにパイプが残ると sleep の終了まで戻らない。
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(
            !Command::new("/bin/kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    }
}
