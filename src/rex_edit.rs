use serde_json::{Value, json};
use std::fs;
use std::io;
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

pub struct Job {
    pub result: mpsc::Receiver<io::Result<Option<String>>>,
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Job {
    pub fn start(text: &str, cursor: usize) -> io::Result<Option<Self>> {
        if !std::env::var("TERM_PROGRAM").is_ok_and(|name| name.eq_ignore_ascii_case("rex"))
            || std::env::var_os("AGENT_DESK_DRAFT_EDITOR").is_some_and(|value| value == "internal")
        {
            return Ok(None);
        }
        let Ok(anchor) = std::env::var("REX_BLOCK") else {
            return Ok(None);
        };
        if !anchor.starts_with("block:") {
            return Ok(None);
        }
        let nvim = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("nvim"))
                .find(|path| path.is_absolute() && path.is_file())
        });
        let Some(nvim) = nvim else { return Ok(None) };
        let dir = Scratch::new()?;
        fs::write(dir.0.join("draft.txt"), text)?;
        fs::write(dir.0.join("setup.lua"), NVIM_SETUP)?;
        let text_before = &text[..cursor];
        let line = text_before.bytes().filter(|&byte| byte == b'\n').count() + 1;
        let col = text_before.rsplit('\n').next().unwrap_or_default().len() + 1;
        let (stop, cancelled) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let worker = thread::spawn(move || {
            let outcome = edit(&anchor, &nvim, &dir.0, line, col, cancelled);
            let _ = finished.send(outcome);
        });
        Ok(Some(Self {
            result,
            stop: Some(stop),
            worker: Some(worker),
        }))
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("agent-desk-draft-{}-{stamp}", std::process::id()));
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

fn edit(
    anchor: &str,
    nvim: &Path,
    dir: &Path,
    line: usize,
    col: usize,
    cancelled: mpsc::Receiver<()>,
) -> io::Result<Option<String>> {
    let parent = rex(&["block", "inspect", anchor, "--json"])?;
    let session = field(&parent, "session_id")?;
    let window = field(&parent["block"], "window_id")?;
    let request = json!({
        "window_id": window, "bounds": [0.1, 0.1, 0.8, 0.8], "focus": true,
        "layout": { "block": {
            "flavor": "com.superlogical.terminal.shell", "label": "agent-desk draft",
            "options": { "shell": "none", "exit": { "on_completion": true, "quick_exit_threshold_ms": 0 },
                "command": [nvim.to_str().ok_or_else(|| io::Error::other("nvim のパスが無効です"))?, "--clean", "-n", "-i", "NONE",
                    "-S", dir.join("setup.lua").to_str().ok_or_else(|| io::Error::other("一時ファイルのパスが無効です"))?,
                    "-c", &format!("call cursor({line},{col})"), "--",
                    dir.join("draft.txt").to_str().ok_or_else(|| io::Error::other("下書きのパスが無効です"))?]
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
    let editor = created["block_ids"][0]
        .as_str()
        .ok_or_else(|| io::Error::other("Rex の応答に編集ペイン ID がありません"))?;
    let outcome = (|| {
        loop {
            if !matches!(
                cancelled.recv_timeout(Duration::from_millis(250)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                return Ok(None);
            }
            let reply = rex(&["block", "ls", "-s", session, "--json"])?;
            let blocks = reply["blocks"]
                .as_array()
                .ok_or_else(|| io::Error::other("Rex のペイン一覧がありません"))?;
            if !blocks.iter().any(|block| {
                block["block_id"].as_str() == Some(editor) && block["window_id"].is_string()
            }) {
                // :wq だけが結果ファイルを公開し、通常の終了やペインを閉じた場合は元の下書きを保持する。
                return match fs::read_to_string(dir.join("result")) {
                    Ok(text) => Ok(Some(text)),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(err) => Err(err),
                };
            }
        }
    })();
    if outcome.is_err() || cancelled.try_recv() == Err(mpsc::TryRecvError::Disconnected) {
        let _ = rex(&[
            "api",
            "call",
            "-s",
            session,
            "block.close",
            &json!({ "block_id": editor }).to_string(),
        ]);
    }
    outcome
}
