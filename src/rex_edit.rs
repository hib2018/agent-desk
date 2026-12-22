use serde_json::{Value, json};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const NVIM_SETUP: &str = r#"
local draft = vim.api.nvim_get_current_buf()
local path = vim.api.nvim_buf_get_name(draft)
local result = vim.fs.dirname(path) .. '/result'
vim.api.nvim_buf_set_lines(draft, 0, -1, false, vim.fn.readfile(path, 'b'))
vim.bo.buftype = 'nofile'
vim.bo.modified = false
vim.opt.swapfile = false
vim.opt.undofile = false
vim.opt.modeline = false
vim.api.nvim_create_user_command('AgentDeskApply', function()
  local lines = vim.api.nvim_buf_get_lines(draft, 0, -1, false)
  if vim.fn.writefile(lines, result .. '.tmp', 'b') ~= 0 or vim.fn.rename(result .. '.tmp', result) ~= 0 then
    error('agent-desk: cannot return the draft')
  end
  vim.cmd('qa!')
end, {})
vim.cmd([[cnoreabbrev <expr> wq getcmdtype() ==# ':' && getcmdline() ==# 'wq' ? 'AgentDeskApply' : 'wq']])
"#;

pub struct Job<T = Option<String>> {
    pub result: mpsc::Receiver<io::Result<T>>,
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl<T: Send + 'static> Job<T> {
    pub(crate) fn spawn(
        task: impl FnOnce(mpsc::Receiver<()>) -> io::Result<T> + Send + 'static,
    ) -> Self {
        let (stop, cancelled) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = finished.send(task(cancelled));
        });
        Self {
            result,
            stop: Some(stop),
            worker: Some(worker),
        }
    }
}

pub(crate) fn anchor() -> Option<String> {
    if !std::env::var("TERM_PROGRAM").is_ok_and(|name| name.eq_ignore_ascii_case("rex")) {
        return None;
    }
    std::env::var("REX_BLOCK")
        .ok()
        .filter(|id| id.starts_with("block:"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Idle,
    Working,
    Permission,
    Done,
    Error,
}

pub(crate) struct ProgramStatus {
    enabled: bool,
    parent: State,
    agent_waiting: bool,
    last: Option<State>,
}

impl ProgramStatus {
    pub fn new() -> Self {
        Self {
            enabled: anchor().is_some() && io::stdout().is_terminal(),
            parent: State::Idle,
            agent_waiting: false,
            last: None,
        }
    }

    pub fn set(&mut self, state: State) {
        self.parent = state;
        self.emit(self.current());
    }

    pub fn agent_waiting(&mut self, waiting: bool) {
        if self.agent_waiting != waiting {
            self.agent_waiting = waiting;
            self.emit(self.current());
        }
    }

    fn current(&self) -> State {
        if self.agent_waiting {
            State::Permission
        } else {
            self.parent
        }
    }

    fn emit(&mut self, state: State) {
        if !self.enabled || self.last == Some(state) {
            return;
        }
        let pairs = match state {
            State::Idle => "state=idle",
            State::Working => "state=working",
            State::Permission => "state=blocked:kind=permission",
            State::Done => "state=done",
            State::Error => "state=error",
        };
        let mut output = io::stdout().lock();
        // OSC 7501 には固定の状態だけを載せ、操作の詳細やチャット本文は渡さない。
        if write!(output, "\x1b]7501;{pairs}:app=agent-desk\x1b\\")
            .and_then(|()| output.flush())
            .is_ok()
        {
            self.last = Some(state);
        }
    }
}

impl Drop for ProgramStatus {
    fn drop(&mut self) {
        if matches!(self.last, Some(State::Working | State::Permission)) {
            self.emit(State::Idle);
        }
    }
}

pub(crate) fn program_path(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|path| path.is_absolute() && path.is_file())
    })
}

impl Job {
    pub fn start(text: &str, cursor: usize) -> io::Result<Option<Self>> {
        if std::env::var_os("AGENT_DESK_DRAFT_EDITOR").is_some_and(|value| value == "internal") {
            return Ok(None);
        }
        let Some(anchor) = anchor() else {
            return Ok(None);
        };
        let Some(nvim) = program_path("nvim") else {
            return Ok(None);
        };
        let dir = Scratch::new("draft")?;
        fs::write(dir.0.join("draft.txt"), text)?;
        fs::write(dir.0.join("setup.lua"), NVIM_SETUP)?;
        let text_before = &text[..cursor];
        let line = text_before.bytes().filter(|&byte| byte == b'\n').count() + 1;
        let col = text_before.rsplit('\n').next().unwrap_or_default().len() + 1;
        Ok(Some(Self::spawn(move |cancelled| {
            edit(&anchor, &nvim, &dir.0, line, col, cancelled)
        })))
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new(purpose: &str) -> io::Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "agent-desk-{purpose}-{}-{stamp}",
            std::process::id()
        ));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rex(args: &[&str]) -> io::Result<Value> {
    let output = Command::new("rex")
        .args(["--autostart=false", "--timeout", "2s"])
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Rex: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    serde_json::from_slice(&output.stdout).map_err(io::Error::other)
}

fn field<'a>(value: &'a Value, key: &str) -> io::Result<&'a str> {
    value[key]
        .as_str()
        .ok_or_else(|| io::Error::other(format!("Rex の応答に {key} がありません")))
}

pub(crate) fn open_chat_tab(anchor: &str, id: &str) -> io::Result<()> {
    let parent = rex(&["block", "inspect", anchor, "--json"])?;
    let session = field(&parent, "session_id")?;
    let cwd = std::env::current_dir()?;
    let exe = std::env::current_exe()?;
    let cwd = cwd
        .to_str()
        .ok_or_else(|| io::Error::other("作業ディレクトリが UTF-8 ではありません"))?;
    let exe = exe
        .to_str()
        .ok_or_else(|| io::Error::other("実行ファイル名が UTF-8 ではありません"))?;
    let created = rex(&[
        "window",
        "new",
        "-s",
        session,
        "agent-desk 分岐",
        "-c",
        cwd,
        "--shell=none",
        "--json",
        "--",
        exe,
        "--tui",
        "--session",
        id,
    ])?;
    field(&created, "window_id")?;
    Ok(())
}

pub(crate) fn edit_note(anchor: String, path: PathBuf) -> io::Result<Job<()>> {
    let nvim = program_path("nvim")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "PATH に nvim がありません"))?;
    let cwd = std::env::current_dir()?;
    let mut command = Command::new(nvim);
    command
        .args(["--cmd", "set nomodeline noexrc", "--"])
        .arg(path);
    Ok(Job::spawn(move |cancelled| {
        // 実ファイルの未保存編集を失わないよう、agent-desk が終了しても編集ペインは残す。
        float(&anchor, "agent-desk Note", &cwd, &command, cancelled, false)?;
        Ok(())
    }))
}

pub(crate) fn float(
    anchor: &str,
    title: &str,
    cwd: &Path,
    command: &Command,
    cancelled: mpsc::Receiver<()>,
    close_on_interrupt: bool,
) -> io::Result<bool> {
    let parent = rex(&["block", "inspect", anchor, "--json"])?;
    let session = field(&parent, "session_id")?;
    let window = field(&parent["block"], "window_id")?;
    let args: Vec<_> = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| io::Error::other("Rex に渡す引数が UTF-8 ではありません"))
        })
        .collect::<io::Result<_>>()?;
    let request = json!({
        "window_id": window, "bounds": [0.1, 0.1, 0.8, 0.8], "focus": true,
        "layout": { "block": {
            "flavor": "com.superlogical.terminal.shell", "label": title,
            "options": { "shell": "none", "exit": { "on_completion": true, "quick_exit_threshold_ms": 0 },
                "command": args, "cwd": cwd.to_str().ok_or_else(|| io::Error::other("作業ディレクトリが UTF-8 ではありません"))?
            }
        } }
    });
    let created = rex(&[
        "api",
        "call",
        "-s",
        session,
        "session.new_layer",
        &request.to_string(),
    ])?;
    let block_id = created["block_ids"][0]
        .as_str()
        .ok_or_else(|| io::Error::other("Rex の応答にペイン ID がありません"))?;
    let outcome = (|| {
        loop {
            if !matches!(
                cancelled.recv_timeout(Duration::from_millis(250)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                return Ok(false);
            }
            let reply = rex(&["block", "ls", "-s", session, "--json"])?;
            let blocks = reply["blocks"]
                .as_array()
                .ok_or_else(|| io::Error::other("Rex のペイン一覧がありません"))?;
            if !blocks.iter().any(|block| {
                block["block_id"].as_str() == Some(block_id) && block["window_id"].is_string()
            }) {
                return Ok(true);
            }
        }
    })();
    if close_on_interrupt && !matches!(outcome, Ok(true)) {
        let _ = rex(&[
            "api",
            "call",
            "-s",
            session,
            "block.close",
            &json!({ "block_id": block_id }).to_string(),
        ]);
    }
    outcome
}

fn edit(
    anchor: &str,
    nvim: &Path,
    dir: &Path,
    line: usize,
    col: usize,
    cancelled: mpsc::Receiver<()>,
) -> io::Result<Option<String>> {
    let mut command = Command::new(nvim);
    command
        .args(["--clean", "-n", "-i", "NONE", "-S"])
        .arg(dir.join("setup.lua"))
        .args(["-c", &format!("call cursor({line},{col})"), "--"])
        .arg(dir.join("draft.txt"));
    if !float(
        anchor,
        "agent-desk draft",
        &std::env::current_dir()?,
        &command,
        cancelled,
        true,
    )? {
        return Ok(None);
    }
    // :wq で公開された結果だけを下書きへ反映する。
    match fs::read_to_string(dir.join("result")) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[test]
fn pending_agent_permission_masks_parent_until_answered() {
    let mut status = ProgramStatus::new();
    status.enabled = false;
    status.agent_waiting(true);
    status.set(State::Working);
    assert!(status.current() == State::Permission);
    status.set(State::Done);
    assert!(status.current() == State::Permission);
    status.agent_waiting(false);
    assert!(status.current() == State::Done);
    status.set(State::Permission);
    status.agent_waiting(true);
    status.agent_waiting(false);
    assert!(status.current() == State::Permission);
}
