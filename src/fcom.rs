use crate::backend::terminal_text;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;

pub enum Event {
    Plan(String),
    Done(io::Result<&'static str>),
}

pub struct Job {
    pub events: mpsc::Receiver<Event>,
    pub approval: Option<mpsc::Sender<()>>,
}

impl Job {
    pub fn start() -> io::Result<Self> {
        let mut child = Command::new("fcom")
            .arg("--json-stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (events, receiver) = mpsc::channel();
        let (approval, decision) = mpsc::channel();
        std::thread::spawn(move || {
            let result = (|| {
                let first = frame(&mut output)?;
                let (result, approved) = if first["event"] == "plan" {
                    let (id, text) = plan(&first)?;
                    let approved =
                        events.send(Event::Plan(text)).is_ok() && decision.recv().is_ok();
                    // 承認は表示した計画を出したプロセスにだけ返し、取消時は EOF を送る。
                    if approved {
                        writeln!(input, "{}", json!({"action": "approve", "plan_id": id}))?;
                    }
                    drop(input);
                    (frame(&mut output)?, approved)
                } else {
                    (first, false)
                };
                match (
                    result["event"].as_str(),
                    result["status"].as_str(),
                    approved,
                ) {
                    (Some("result"), Some("committed"), true) => Ok("コミットが完了しました。"),
                    (Some("result"), Some("cancelled"), false) => Ok("コミットを取り消しました。"),
                    (Some("result"), Some("no_changes"), false) => {
                        Ok("コミットする変更はありません。")
                    }
                    (Some("error"), _, _) => Err(io::Error::other(terminal_text(
                        result["message"].as_str().unwrap_or("詳細不明"),
                    ))),
                    _ => Err(io::Error::other("fcom の結果が不正です")),
                }
            })();
            drop(output);
            let status = child.wait();
            let result = result.and_then(|message| {
                let status = status?;
                if status.success() {
                    Ok(message)
                } else {
                    Err(io::Error::other(status.to_string()))
                }
            });
            let _ = events.send(Event::Done(result));
        });
        Ok(Self {
            events: receiver,
            approval: Some(approval),
        })
    }
}

fn frame(output: &mut impl BufRead) -> io::Result<Value> {
    const LIMIT: u64 = 2 * 1024 * 1024;
    let mut line = Vec::new();
    output.take(LIMIT + 1).read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Err(io::Error::other(
            "fcom が応答しませんでした（--json-stdio 対応版が必要です）",
        ));
    }
    if line.len() as u64 > LIMIT || !line.ends_with(b"\n") {
        return Err(io::Error::other(
            "fcom の応答が長すぎるか途中で途切れました",
        ));
    }
    serde_json::from_slice(&line).map_err(|_| io::Error::other("fcom の応答が JSON ではありません"))
}

fn plan(value: &Value) -> io::Result<(&str, String)> {
    let invalid = || io::Error::other("fcom のコミット計画が不正です");
    let id = value["plan_id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .ok_or_else(invalid)?;
    let commits = value["commits"]
        .as_array()
        .filter(|commits| !commits.is_empty())
        .ok_or_else(invalid)?;
    let mut text = String::new();
    for (index, commit) in commits.iter().enumerate() {
        let message = commit["message"]
            .as_str()
            .filter(|message| !message.trim().is_empty())
            .ok_or_else(invalid)?;
        text.push_str(&format!("{}. {}\n", index + 1, terminal_text(message)));
        let files = commit["files"]
            .as_array()
            .filter(|files| !files.is_empty())
            .ok_or_else(invalid)?;
        for file in files {
            let path = file["path"]
                .as_str()
                .filter(|path| !path.is_empty())
                .ok_or_else(invalid)?;
            let counts = match file["binary"].as_bool() {
                Some(true) if file["added"].is_null() && file["removed"].is_null() => {
                    "binary".into()
                }
                Some(false) => format!(
                    "+{}/-{}",
                    file["added"].as_u64().ok_or_else(invalid)?,
                    file["removed"].as_u64().ok_or_else(invalid)?
                ),
                _ => return Err(invalid()),
            };
            text.push_str(&format!("   {} ({counts})\n", terminal_text(path)));
        }
        text.push('\n');
    }
    Ok((id, text))
}

#[test]
fn plan_formats_valid_data_and_rejects_missing_counts() {
    let mut value = json!({"plan_id":"test", "commits":[{"message":"fix: title", "files":[
        {"path":"src/a\nb", "binary":false, "added":3, "removed":2}
    ]}]});
    assert_eq!(
        plan(&value).unwrap(),
        ("test", "1. fix: title\n   src/a\\nb (+3/-2)\n\n".into())
    );
    value["commits"][0]["files"][0]["removed"] = Value::Null;
    assert!(plan(&value).is_err());
}
