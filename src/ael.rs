use crate::backend::terminal_text;
use serde_json::Value;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const OUTPUT_LIMIT: u64 = 4 * 1024 * 1024;

pub struct Location {
    file: String,
    pub line: u32,
}

impl Location {
    fn parse(value: &Value, line_key: &str) -> Option<Self> {
        let file = value["file"].as_str()?;
        let path = Path::new(file);
        if path.as_os_str().is_empty()
            || !path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
            || file.chars().any(char::is_control)
        {
            return None;
        }
        let line = u32::try_from(value[line_key].as_u64()?).ok()?.max(1);
        Some(Self {
            file: file.into(),
            line,
        })
    }

    pub fn label(&self) -> String {
        format!("{}:{}", terminal_text(&self.file), self.line)
    }

    pub fn local_file(&self, root: &Path) -> io::Result<PathBuf> {
        let path = root.join(&self.file).canonicalize()?;
        if path.starts_with(root) && path.is_file() {
            Ok(path)
        } else {
            Err(io::Error::other(
                "リポジトリ内の通常ファイルを開いてください",
            ))
        }
    }
}

#[derive(PartialEq, Eq)]
enum RowKind {
    Change,
    Drift,
    Check,
}

pub struct Row {
    kind: RowKind,
    pub title: String,
    pub detail: String,
    pub entity: Option<String>,
    pub location: Option<Location>,
}

impl Row {
    pub fn is_check_diagnostic(&self) -> bool {
        self.kind == RowKind::Check
    }
}

pub struct Report {
    pub root: PathBuf,
    pub base: String,
    pub check: String,
    pub rows: Vec<Row>,
}

pub enum Review {
    Unsupported(String),
    Report(Report),
}

pub(crate) fn run(command: &mut Command) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    run_bounded(
        command.stdin(Stdio::null()),
        Duration::from_secs(15),
        || false,
    )
}

pub(crate) fn run_bounded(
    command: &mut Command,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (sender, receiver) = mpsc::channel();
    let read = |index, reader: Box<dyn Read + Send>, sender: mpsc::Sender<_>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let outcome = reader
                .take(OUTPUT_LIMIT + 1)
                .read_to_end(&mut bytes)
                .and_then(|_| {
                    if bytes.len() as u64 > OUTPUT_LIMIT {
                        Err(io::Error::other("コマンドの出力上限を超えました"))
                    } else {
                        Ok(bytes)
                    }
                });
            let _ = sender.send((index, outcome));
        });
    };
    read(0, Box::new(child.stdout.take().unwrap()), sender.clone());
    read(1, Box::new(child.stderr.take().unwrap()), sender);
    let deadline = Instant::now() + timeout;
    let wait = || {
        if cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "コマンドを中止しました",
            ));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "コマンドの応答がタイムアウトしました",
            ));
        }
        Ok(left.min(Duration::from_millis(100)))
    };
    let mut output = [Vec::new(), Vec::new()];
    let result = (|| {
        for _ in 0..2 {
            let (index, bytes) = loop {
                match receiver.recv_timeout(wait()?) {
                    Ok(output) => break output,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(err) => return Err(io::Error::other(err)),
                }
            };
            output[index] = bytes?;
        }
        loop {
            if let Some(status) = child.try_wait()? {
                break Ok(status);
            }
            wait()?;
            std::thread::sleep(Duration::from_millis(10));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let [stdout, stderr] = output;
    result.map(|status| (status, stdout, stderr))
}

fn failure(status: ExitStatus, stderr: &[u8]) -> io::Error {
    let detail: String = String::from_utf8_lossy(stderr)
        .trim()
        .chars()
        .take(500)
        .collect();
    io::Error::other(if detail.is_empty() {
        status.to_string()
    } else {
        format!("{status}: {}", terminal_text(&detail))
    })
}

fn git(args: &[&str], directory: &Path) -> io::Result<String> {
    let (status, stdout, stderr) = run(Command::new("git").args(args).current_dir(directory))?;
    if !status.success() {
        return Err(failure(status, &stderr));
    }
    String::from_utf8(stdout)
        .map(|text| text.trim_end_matches('\n').to_owned())
        .map_err(io::Error::other)
}

pub(crate) fn git_root(cwd: &Path) -> io::Result<PathBuf> {
    PathBuf::from(git(&["rev-parse", "--show-toplevel"], cwd)?).canonicalize()
}

fn invoke(root: &Path, args: &[&str]) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    run(Command::new("ael").args(args).current_dir(root))
}

impl Review {
    pub fn load() -> io::Result<Self> {
        let cwd = std::env::current_dir()?;
        let root = match git_root(&cwd) {
            Ok(path) => path,
            Err(err) => {
                return Ok(Self::Unsupported(format!(
                    "Git リポジトリを取得できません: {err}"
                )));
            }
        };
        if !root.join(".ael/kcl.mod").is_file() {
            return Ok(Self::Unsupported(
                "このリポジトリでは AEL が未設定です。".into(),
            ));
        }
        let base = git(&["rev-parse", "--verify", "HEAD^{commit}"], &root)?;
        let (status, stdout, stderr) =
            match invoke(&root, &["diff", "--no-daemon", "--base", &base, "--json"]) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Ok(Self::Unsupported("PATH に ael がありません。".into()));
                }
                other => other?,
            };
        if !status.success() {
            return Err(failure(status, &stderr));
        }
        let mut rows = parse_diff(&serde_json::from_slice(&stdout)?)?;
        let check = match invoke(&root, &["check", "--no-daemon", "--base", &base, "--json"]) {
            Ok((status, stdout, stderr)) => {
                match serde_json::from_slice::<Value>(&stdout)
                    .map_err(io::Error::from)
                    .and_then(|value| parse_check(&value, status.code(), &mut rows))
                {
                    Ok(summary) => summary,
                    Err(err) if !status.success() => {
                        format!("検査失敗: {}（{err}）", failure(status, &stderr))
                    }
                    Err(err) => format!("検査結果を読めません: {err}"),
                }
            }
            Err(err) => format!("検査失敗: {err}"),
        };
        Ok(Self::Report(Report {
            root,
            base,
            check,
            rows,
        }))
    }
}

fn array<'a>(value: &'a Value, field: &str) -> io::Result<&'a [Value]> {
    value[field]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| io::Error::other(format!("AEL JSON に {field} 配列がありません")))
}

fn text(value: &Value, field: &str) -> String {
    value[field].as_str().map(terminal_text).unwrap_or_default()
}

fn entity(value: &Value) -> Option<String> {
    let kind = value["kind"].as_str()?;
    let id = value["id"].as_str()?;
    if kind.is_empty()
        || id.is_empty()
        || !(kind
            .bytes()
            .chain(id.bytes())
            .all(|ch| ch.is_ascii_alphanumeric() || b"_.:-".contains(&ch)))
    {
        return None;
    }
    Some(format!("{kind}.{id}"))
}

fn parse_diff(value: &Value) -> io::Result<Vec<Row>> {
    let changes = array(value, "changes")?;
    let drift = array(value, "drift_findings")?;
    let mut rows: Vec<_> = changes
        .iter()
        .map(|change| {
            let key = entity(&change["key"]);
            let title = text(change, "title");
            let title = if title.is_empty() {
                key.clone().unwrap_or_else(|| "名称なし".into())
            } else {
                title
            };
            Row {
                kind: RowKind::Change,
                title: format!("仕様 {} · {title}", text(change, "change")),
                detail: text(change, "headline"),
                entity: key,
                location: None,
            }
        })
        .collect();
    rows.extend(
        drift
            .iter()
            .map(|item| diagnostic(RowKind::Drift, "差分", item)),
    );
    Ok(rows)
}

fn diagnostic(kind: RowKind, label: &str, item: &Value) -> Row {
    Row {
        kind,
        title: format!(
            "{label} {} · {}",
            text(item, "severity"),
            text(item, "rule")
        ),
        detail: text(item, "message"),
        entity: entity(&item["entity"]),
        location: Location::parse(&item["loc"], "line"),
    }
}

fn parse_check(value: &Value, code: Option<i32>, rows: &mut Vec<Row>) -> io::Result<String> {
    let diagnostics = array(value, "diagnostics")?;
    rows.extend(
        diagnostics
            .iter()
            .map(|item| diagnostic(RowKind::Check, "検査", item)),
    );
    Ok(match (code, value["status"].as_str()) {
        (Some(3), _) => "仕様変更が未承認のため検査未完了".into(),
        (Some(0), Some("evaluated")) => {
            format!("検査完了 · 診断{}件（テスト未実行）", diagnostics.len())
        }
        (Some(1), Some("evaluated")) => format!(
            "検査で問題を検出 · 診断{}件（テスト未実行）",
            diagnostics.len()
        ),
        _ => format!("検査未完了 · 終了コード {code:?}"),
    })
}
fn inspect(root: &Path, key: &str) -> io::Result<Option<Value>> {
    let (status, stdout, stderr) = invoke(root, &["inspect", "--no-daemon", "--json", "--", key])?;
    if status.code() == Some(2) {
        return Ok(None);
    }
    if !status.success() {
        return Err(failure(status, &stderr));
    }
    Ok(Some(serde_json::from_slice(&stdout)?))
}

pub(crate) fn entity_summary(root: &Path, key: &str) -> io::Result<String> {
    if !root.join(".ael/kcl.mod").is_file() {
        return Err(io::Error::other("このリポジトリでは AEL が未設定です"));
    }
    let value =
        inspect(root, key)?.ok_or_else(|| io::Error::other("該当する AEL 仕様がありません"))?;
    let item = array(&value, "entities")?
        .iter()
        .find(|item| entity(&item["key"]).as_deref() == Some(key))
        .ok_or_else(|| io::Error::other("AEL の仕様 ID を kind.id の形式で指定してください"))?;
    Ok(format!(
        "{}\n{}",
        text(item, "title"),
        text(item, "statement")
    ))
}

pub fn anchor(root: &Path, key: &str) -> io::Result<Option<Location>> {
    let Some(value) = inspect(root, key)? else {
        return Ok(None);
    };
    Ok(array(&value, "resolved_anchors")?
        .iter()
        .find_map(|anchor| {
            (entity(&anchor["entity"]).as_deref() == Some(key))
                .then(|| Location::parse(anchor, "start_line"))
                .flatten()
        }))
}

#[test]
fn separates_spec_changes_from_diagnostics_and_rejects_escaping_locations() {
    let doc = serde_json::json!({"changes":[{"change":"added","key":{"kind":"operation","id":"ui::fork"},"title":"Fork"}],
        "drift_findings":[{"severity":"warning","rule":"drift/test","message":"m\u{1b}","loc":{"file":"../outside.rs","line":1}}]});
    let mut rows = parse_diff(&doc).unwrap();
    assert_eq!(rows[0].entity.as_deref(), Some("operation.ui::fork"));
    assert!(rows[0].kind == RowKind::Change && rows[1].kind == RowKind::Drift);
    assert_eq!(rows[1].detail, "m\\u{1b}");
    assert!(rows[1].location.is_none());
    let check = serde_json::json!({"status":"evaluated","diagnostics":[{"severity":"error","rule":"arch/rule","loc":{"file":"src/tui.rs","line":20}}]});
    assert!(
        parse_check(&check, Some(1), &mut rows)
            .unwrap()
            .contains("問題を検出")
    );
    assert_eq!(rows[2].location.as_ref().unwrap().label(), "src/tui.rs:20");
    assert!(parse_diff(&serde_json::json!({"changes":[]})).is_err());
}
