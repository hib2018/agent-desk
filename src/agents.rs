use crate::{
    Message, Role,
    backend::{PermissionRequest, Provider, terminal_text},
    chat::Conversation,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default)]
pub struct Config {
    pub id: String,
    pub name: String,
    pub provider: Provider,
    pub cwd: PathBuf,
    pub model: String,
    pub role: String,
    pub instructions: String,
    pub stages: Vec<String>,
    pub features: Vec<String>,
    pub auto_start: bool,
}
impl Config {
    pub fn allows(&self, name: &str) -> bool {
        self.features.iter().any(|f| f == name)
    }
    pub fn prompt(&self, text: &str) -> String {
        if self.instructions.is_empty() && self.role.is_empty() {
            text.into()
        } else {
            format!(
                "役割: {}\n個別指示: {}\n\n{}",
                self.role, self.instructions, text
            )
        }
    }
    pub fn parse(v: &Value) -> Result<Self, String> {
        let object = v.as_object().ok_or("設定は JSON オブジェクトです")?;
        for (key, value) in object {
            if !match key.as_str() {
                "id" | "name" | "role" | "instructions" | "provider" | "model" | "cwd" => {
                    value.is_string()
                }
                "auto_start" => value.is_boolean(),
                "stages" | "features" => value.is_array(),
                _ => false,
            } {
                return Err(format!("未対応の設定または型: {key}"));
            }
        }
        let get = |key: &str| v[key].as_str().unwrap_or_default().to_string();
        let id = get("id");
        let provider = Provider::ALL
            .iter()
            .copied()
            .find(|p| p.label().eq_ignore_ascii_case(&get("provider")))
            .ok_or("Provider を選択してください")?;
        let model = get("model");
        if !model.is_empty() && provider != Provider::Fx {
            return Err("モデル指定は fx のみ対応しています".into());
        }
        let mut stages = vec![];
        for stage in v["stages"].as_array().into_iter().flatten() {
            let name = stage.as_str().unwrap_or_default();
            if !matches!(name, "調査" | "計画" | "検証" | "実装")
                || (name == "実装" && provider != Provider::Fx)
            {
                return Err("未対応の工程です。実装は fx のみ".into());
            }
            stages.push(name.to_string());
        }
        if !object.contains_key("stages") {
            stages = vec!["調査".into(), "計画".into(), "検証".into()];
            if provider == Provider::Fx {
                stages.push("実装".into())
            }
        }
        let mut features = vec![];
        if let Some(list) = v["features"].as_array() {
            for entry in list {
                let name = entry.as_str().unwrap_or_default();
                if !matches!(name, "chat" | "tasks" | "delegate") {
                    return Err("機能は chat / tasks / delegate のみ".into());
                }
                features.push(name.into());
            }
        } else {
            features = vec!["chat".into(), "tasks".into(), "delegate".into()];
        }
        Ok(Self {
            features,
            name: v["name"].as_str().unwrap_or(&id).to_string(),
            id,
            provider,
            model,
            cwd: v["cwd"].as_str().unwrap_or(".").into(),
            role: get("role"),
            instructions: get("instructions"),
            stages,
            auto_start: v["auto_start"].as_bool().unwrap_or(false),
        })
    }
    pub fn value(&self) -> Value {
        json!({"id":self.id,"name":self.name,"provider":self.provider.label(),"cwd":self.cwd,"model":self.model,"role":self.role,"instructions":self.instructions,"stages":self.stages,"features":self.features,"auto_start":self.auto_start})
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum State {
    Offline,
    Starting,
    Idle,
    Running,
    WaitingForPermission,
    WaitingForReview,
    Cancelling,
    Stopping,
    Failed,
}

struct Worker {
    tx: Sender<Value>,
    events: Receiver<Value>,
    thread: JoinHandle<()>,
    fatal: Option<String>,
}

impl Worker {
    fn spawn(config: Config, session: String) -> Self {
        let (tx, input) = mpsc::channel::<Value>();
        let (out, events) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut cmd = Command::new(std::env::current_exe().expect("実行パス"));
            // 起動元の Git 環境変数で別の worktree が選ばれるのを防ぐ。
            for key in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
                "GIT_OBJECT_DIRECTORY",
                "GIT_PREFIX",
            ] {
                cmd.env_remove(key);
            }
            cmd.current_dir(&config.cwd)
                .args([
                    "--agent-worker",
                    config.provider.label(),
                    &session,
                    &config.model,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    let _ =
                        out.send(json!({"event":"fatal","text":format!("ワーカー起動失敗: {e}")}));
                    return;
                }
            };
            let stdout = child.stdout.take().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let reader = thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let Ok(event) = serde_json::from_str(&line) else {
                        break;
                    };
                    if out.send(event).is_err() {
                        break;
                    }
                }
            });
            let writer = thread::spawn(move || {
                for request in input {
                    if writeln!(stdin, "{request}").is_err() || request["op"] == "stop" {
                        break;
                    }
                }
            });
            let mut stop = None;
            loop {
                if !matches!(child.try_wait(), Ok(None)) {
                    break;
                }
                if writer.is_finished() || reader.is_finished() {
                    if stop.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(2) {
                        #[cfg(unix)]
                        let _ = Command::new("/bin/kill")
                            .args(["-KILL", &format!("-{}", child.id())])
                            .status();
                        let _ = child.kill();
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(25));
            }
            let _ = child.wait();
            let _ = reader.join();
        });
        Self {
            tx,
            events,
            thread,
            fatal: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Cancelled,
    Failed,
}

pub struct Agent {
    pub config: Config,
    pub state: State,
    pub session: String,
    pub chat: Conversation,
    pub branch: String,
    pub model: String,
    pub pending: Option<PermissionRequest>,
    pub unread: bool,
    pub last: String,
    pub outcome: Option<Outcome>,
    pub generation: u64,
    pub diff: String,
    pub started: Option<Instant>,
    pub turn: u64,
    lease: Option<Lease>,
    worker: Option<Worker>,
    restart: bool,
}
impl Agent {
    fn new(config: Config) -> Self {
        Self {
            config,
            state: State::Offline,
            session: String::new(),
            chat: Conversation::default(),
            branch: String::new(),
            model: String::new(),
            pending: None,
            unread: false,
            last: String::new(),
            outcome: None,
            generation: 0,
            diff: String::new(),
            started: None,
            turn: 0,
            lease: None,
            worker: None,
            restart: false,
        }
    }
    pub fn start(&mut self) -> Result<(), String> {
        if self.worker.is_some() {
            return Err("起動済みです".into());
        }
        if self.config.cwd.canonicalize().as_ref().ok() != Some(&self.config.cwd) {
            return Err("作業場所を再確認してください".into());
        }
        self.generation += 1;
        self.state = State::Starting;
        self.last.clear();
        let target = if self.config.provider == Provider::Sakana {
            String::new()
        } else {
            self.session.clone()
        };
        self.worker = Some(Worker::spawn(self.config.clone(), target));
        Ok(())
    }
    pub fn stop(&mut self, restart: bool) {
        self.pending = None;
        self.restart = restart;
        if let Some(w) = &self.worker {
            self.state = State::Stopping;
            let _ = w.tx.send(json!({"op":"stop"}));
        } else {
            self.state = State::Offline;
            self.restart_if_requested();
        }
    }
    fn restart_if_requested(&mut self) {
        if std::mem::take(&mut self.restart) {
            self.start_in_background();
        }
    }
    fn start_in_background(&mut self) {
        if let Err(e) = self.start() {
            self.state = State::Failed;
            self.last = e;
            self.chat.notice(self.last.clone());
            self.unread = true;
        }
    }
    fn request(&self, request: Value) -> Result<(), String> {
        self.worker
            .as_ref()
            .ok_or("未起動です")?
            .tx
            .send(request)
            .map_err(|_| "切断されました".into())
    }
    pub fn cancel(&mut self) -> Result<(), String> {
        if !matches!(self.state, State::Running | State::WaitingForPermission) {
            return Err("実行中ではありません".into());
        }
        self.request(json!({"op":"cancel","turn":self.turn}))?;
        self.pending = None;
        self.state = State::Cancelling;
        Ok(())
    }
    pub fn answer(&mut self, choice: Option<usize>) -> Result<(), String> {
        let request = self.pending.as_ref().ok_or("確認待ちではありません")?;
        if choice.is_some_and(|i| i >= request.options.len()) {
            return Err("選択肢が不正です".into());
        }
        self.request(json!({"op":"answer","turn":self.turn,"choice":choice}))?;
        self.pending = None;
        self.state = State::Running;
        Ok(())
    }
    fn event(&mut self, e: Value) {
        if self.state == State::Stopping {
            return;
        }
        let kind = e["event"].as_str().unwrap_or_default();
        let text = e["text"].as_str().unwrap_or_default();
        if kind == "ready" && self.state == State::Starting {
            self.session = e["session"].as_str().unwrap_or_default().into();
            self.branch = terminal_text(e["branch"].as_str().unwrap_or_default());
            self.model = e["model"].as_str().unwrap_or_default().into();
            self.state = State::Idle;
            return;
        }
        if kind == "fatal" {
            if let Some(worker) = &mut self.worker {
                worker.fatal = Some(format!("接続エラー: {} · R で再起動", terminal_text(text)));
            }
            return;
        }
        if !self.chat.active
            || e["turn"].as_u64() != Some(self.turn)
            || (self.state == State::Cancelling && kind != "done")
        {
            return;
        }
        match kind {
            "text" => {
                self.chat.text(text);
                self.unread = true;
            }
            "tool" => {
                let field = |key: &str| e[key].as_str().map(terminal_text);
                self.last = terminal_text(text);
                self.chat.tool(crate::backend::ToolUpdate {
                    id: format!("{}:{}", self.turn, e["id"].as_str().unwrap_or_default()),
                    starts_call: e["start"] == true,
                    title: field("title"),
                    target: field("target"),
                    kind: field("kind"),
                    status: field("status"),
                });
            }
            "permission" => {
                let options = e["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(|(i, v)| (i.to_string(), terminal_text(v.as_str().unwrap_or_default())))
                    .collect();
                self.pending = Some(PermissionRequest {
                    description: terminal_text(text),
                    options,
                });
                self.state = State::WaitingForPermission;
                self.unread = true;
            }
            "done" => {
                self.lease.take();
                self.chat.finish();
                self.pending = None;
                self.unread = true;
                self.diff = e["diff"].as_str().unwrap_or_default().into();
                let (outcome, label) = if let Some(error) = e["error"].as_str() {
                    self.chat
                        .notice(format!("ターン {} · 送信エラー: {error}", self.turn));
                    (Outcome::Failed, terminal_text(error))
                } else if self.state == State::Cancelling || e["cancelled"] == true {
                    (Outcome::Cancelled, "中止".into())
                } else {
                    (Outcome::Completed, "完了".into())
                };
                self.last = label;
                self.outcome = Some(outcome);
                self.state = State::Idle;
            }
            _ => {}
        }
    }
    fn poll(&mut self) {
        for _ in 0..256 {
            let Some(worker) = &self.worker else { return };
            match worker.events.try_recv() {
                Ok(event) => self.event(event),
                Err(mpsc::TryRecvError::Disconnected) if worker.thread.is_finished() => {
                    let fatal = self.worker.take().and_then(|w| w.fatal);
                    self.lease.take();
                    self.chat.finish();
                    self.pending = None;
                    if self.state == State::Stopping {
                        self.state = State::Offline;
                        self.restart_if_requested();
                    } else {
                        self.state = State::Failed;
                        self.unread = true;
                        self.last = fatal.unwrap_or_else(|| "接続が切れました · R で再起動".into());
                        self.chat.notice(self.last.clone());
                    }
                    return;
                }
                Err(_) => return,
            }
        }
    }
}

pub(crate) const MAX_AGENTS: usize = 32;

pub struct Manager {
    pub agents: BTreeMap<String, Agent>,
    pub limit: usize,
    _owner: Option<Lease>,
}
impl Default for Manager {
    fn default() -> Self {
        Self {
            agents: BTreeMap::new(),
            _owner: None,
            limit: crate::session::state_dir()
                .ok()
                .and_then(|dir| std::fs::read_to_string(dir.join("parallel-limit")).ok())
                .and_then(|s| s.parse().ok())
                .filter(|n| (1..=16).contains(n))
                .unwrap_or(3),
        }
    }
}
impl Manager {
    pub fn put(&mut self, mut config: Config) -> Result<(), String> {
        if config.id.is_empty()
            || config.id.len() > 64
            || !config
                .id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        {
            return Err("ID は英数字・-・_ のみ".into());
        }
        config.cwd = config.cwd.canonicalize().map_err(|e| e.to_string())?;
        if !config.cwd.is_dir() {
            return Err("作業場所が不正です".into());
        }
        if let Some(a) = self.agents.get_mut(&config.id) {
            if a.worker.is_some() {
                return Err("先に停止してください".into());
            }
            if a.config.provider != config.provider || a.config.cwd != config.cwd {
                if !a.chat.messages.is_empty() {
                    return Err(
                        "履歴のある作業場所・接続先は変更できません。別 ID を作成してください"
                            .into(),
                    );
                }
                *a = Agent::new(config);
            } else {
                a.config = config;
            }
        } else {
            if self.agents.len() >= MAX_AGENTS {
                return Err("登録上限です".into());
            }
            self.agents.insert(config.id.clone(), Agent::new(config));
        }
        Ok(())
    }
    fn remove(&mut self, id: &str) -> Result<(), String> {
        if self.agents.get(id).ok_or("未登録です")?.worker.is_some() {
            return Err("先に停止してください".into());
        }
        self.agents.remove(id);
        Ok(())
    }
    pub fn send(&mut self, id: &str, text: &str) -> Result<(), String> {
        if self
            .agents
            .get(id)
            .is_some_and(|a| !a.config.allows("chat"))
        {
            return Err("直接チャットは無効です".into());
        }
        self.dispatch(id, text, Value::Null)
    }
    pub fn dispatch(&mut self, id: &str, text: &str, proposal: Value) -> Result<(), String> {
        if text.trim().is_empty() || text.len() > 65536 {
            return Err("本文は1〜65536バイト".into());
        }
        if self.agents.values().filter(|a| a.chat.active).count() >= self.limit {
            return Err("実行上限です".into());
        }
        let a = self.agents.get_mut(id).ok_or("未登録です")?;
        if a.state != State::Idle {
            return Err("待機中ではありません".into());
        }
        if a.config.cwd.canonicalize().as_ref().ok() != Some(&a.config.cwd) {
            return Err("作業場所が変更されています".into());
        }
        let lease = lease(&a.config.cwd, a.config.provider).map_err(|e| e.to_string())?;
        a.outcome = None;
        a.turn = a.turn.checked_add(1).ok_or("ターン番号の上限です")?;
        let prompt = a.config.prompt(text);
        a.request(json!({"op":"send","turn":a.turn,"text":prompt,"proposal":proposal}))?;
        let id = a.chat.messages.len();
        a.chat.messages.push(Message {
            id,
            role: Role::User,
            text: text.into(),
            attachments: vec![],
        });
        a.lease = lease;
        a.chat.active = true;
        a.state = State::Running;
        a.started = Some(Instant::now());
        a.last.clear();
        a.diff.clear();
        Ok(())
    }
    fn poll(&mut self) -> bool {
        let mut changed = false;
        for agent in self.agents.values_mut() {
            let before = agent.state;
            agent.poll();
            changed |= agent.state != before;
        }
        changed
    }
}
impl Drop for Manager {
    fn drop(&mut self) {
        for a in self.agents.values_mut() {
            a.stop(false)
        }
        for a in self.agents.values_mut() {
            if let Some(w) = a.worker.take() {
                drop(w.tx);
                let _ = w.thread.join();
            }
        }
    }
}

#[test]
fn independent_turns_reject_late_events_and_apply_limit() {
    let mut m = Manager::default();
    for id in ["left", "right"] {
        m.put(Config {
            id: id.into(),
            name: id.into(),
            provider: Provider::Fx,
            cwd: ".".into(),
            model: String::new(),
            ..Config::default()
        })
        .unwrap();
        let a = m.agents.get_mut(id).unwrap();
        a.state = State::Running;
        a.turn = 2;
        a.chat.active = true;
        a.event(json!({"event":"text","turn":1,"text":"late"}));
        a.event(json!({"event":"text","turn":2,"text":id}));
        a.event(json!({"event":"permission","turn":2,"text":id,"options":["yes"]}));
    }
    m.limit = 2;
    assert_eq!(
        m.dispatch("left", "x", Value::Null).unwrap_err(),
        "実行上限です"
    );
    let a = m.agents.get_mut("left").unwrap();
    a.state = State::Cancelling;
    a.event(json!({"event":"text","turn":2,"text":"late"}));
    a.event(json!({"event":"done","turn":2,"cancelled":true}));
    assert_eq!(a.chat.messages[0].text, "left");
    assert!(a.pending.is_none());
    assert_eq!(
        m.agents["right"].pending.as_ref().unwrap().description,
        "right"
    );
    assert_eq!(m.agents["right"].chat.messages[0].text, "right");
}

impl Manager {
    pub fn snapshot(&self) -> Value {
        let rows=self.agents.values().map(|a|{
            let messages=a.chat.messages.iter().map(|m|json!([m.role==Role::User,m.text])).collect::<Vec<_>>();
            json!({"config":a.config.value(),"session":a.session,"turn":a.turn,"messages":messages,"diff":a.diff,"last":a.last})
        }).collect::<Vec<_>>();
        json!({"agents":rows})
    }
    pub fn restore(v: &Value) -> Result<Self, String> {
        let mut m = Self::default();
        for row in v["agents"].as_array().ok_or("管理データが不正です")? {
            let config = Config::parse(&row["config"])?;
            let id = config.id.clone();
            if m.agents.contains_key(&id) {
                return Err("重複した ID".into());
            }
            let unavailable = config.cwd.canonicalize().as_ref().ok() != Some(&config.cwd);
            if unavailable {
                let mut a = Agent::new(config);
                a.state = State::Failed;
                m.agents.insert(id.clone(), a);
            } else {
                m.put(config)?;
            }
            let a = m.agents.get_mut(&id).unwrap();
            a.session = row["session"].as_str().unwrap_or_default().into();
            a.turn = row["turn"].as_u64().unwrap_or_default();
            a.diff = row["diff"].as_str().unwrap_or_default().into();
            a.last = row["last"].as_str().unwrap_or_default().into();
            if unavailable {
                a.last = "作業場所を再確認してください".into();
            }
            for (id, msg) in row["messages"]
                .as_array()
                .ok_or("履歴が不正です")?
                .iter()
                .enumerate()
            {
                a.chat.messages.push(Message {
                    id,
                    role: if msg[0] == true {
                        Role::User
                    } else {
                        Role::Agent
                    },
                    text: msg[1].as_str().ok_or("本文が不正です")?.into(),
                    attachments: vec![],
                });
            }
        }
        Ok(m)
    }
    pub fn limit(&mut self, n: usize) -> Result<(), String> {
        if !(1..=16).contains(&n) {
            return Err("並列数は1〜16".into());
        }
        let path = crate::session::state_dir()
            .map_err(|e| e.to_string())?
            .join("parallel-limit");
        crate::session::write_private_state(&path, n.to_string().as_bytes())
            .map_err(|e| e.to_string())?;
        self.limit = n;
        Ok(())
    }
}
#[derive(Default)]
pub struct Desk {
    pub manager: Manager,
    pub tasks: crate::tasks::Tasks,
}

impl Desk {
    pub fn load() -> Result<Self, String> {
        let dir = crate::session::workspace_state().map_err(|e| e.to_string())?;
        // Rex の別タブでも通常の会話は許し、設定を更新できる管理画面だけを一つに絞る。
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .recursive(true)
            .create(&dir)
            .map_err(|e| e.to_string())?;
        let file = std::fs::File::open(&dir).map_err(|e| e.to_string())?;
        file.try_lock()
            .map_err(|_| "ほかのタブで管理中、またはロック不可")?;
        let mut v: Value = match std::fs::read(dir.join("agents.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"agents":[]}),
            Err(e) => return Err(e.to_string()),
        };
        let tasks =
            crate::tasks::Tasks::restore(v.get_mut("tasks").map(Value::take).unwrap_or_default())?;
        let mut m = Manager::restore(&v)?;
        m._owner = Some(Lease(file));
        for a in m
            .agents
            .values_mut()
            .filter(|a| a.config.auto_start && a.state == State::Offline)
        {
            a.start_in_background();
        }
        Ok(Self { manager: m, tasks })
    }
    pub fn save(&self) -> Result<(), String> {
        let mut v = self.manager.snapshot();
        v["tasks"] = self.tasks.snapshot();
        let path = crate::session::workspace_state()
            .map_err(|e| e.to_string())?
            .join("agents.json");
        crate::session::write_private_state(
            &path,
            &serde_json::to_vec(&v).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())
    }

    pub fn active(&self) -> bool {
        self.manager.agents.values().any(|a| a.worker.is_some())
    }
    pub fn waiting(&self) -> usize {
        self.manager
            .agents
            .values()
            .filter(|a| a.pending.is_some())
            .count()
    }
    pub fn poll(&mut self) -> Result<(), String> {
        if !self.active() {
            return Ok(());
        }
        let changed = self.manager.poll();
        if self.tasks.poll(&mut self.manager) || changed {
            self.save()?;
        }
        Ok(())
    }
    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        if self.tasks.busy(id) {
            return Err("担当中です".into());
        }
        self.manager.remove(id)
    }
}

#[test]
fn settings_restore_without_replaying() {
    let mut manager = Manager::default();
    let v =
        json!({"id":"alpha","provider":"fx","role":"開発","instructions":"確認","model":"test"});
    manager.put(Config::parse(&v).unwrap()).unwrap();
    let a = manager.agents.get_mut("alpha").unwrap();
    a.chat.text("返答");
    a.chat.active = true;
    a.session = "abc".into();
    let m = Manager::restore(&manager.snapshot()).unwrap();
    let b = &m.agents["alpha"];
    assert_eq!(b.chat.messages[0].text, "返答");
    assert_eq!(b.state, State::Offline);
    assert_eq!(b.session, "abc");
    assert_eq!(b.config.role, "開発");
    assert!(Config::parse(&json!({"id":"a","provider":"Pi","model":"x"})).is_err());
    assert!(Config::parse(&json!({"id":"a","provider":"fx","api_key":"bad"})).is_err());
}

pub struct Lease(std::fs::File);
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn lease_root(dir: &std::path::Path) -> &std::path::Path {
    dir.ancestors()
        .find(|p| p.join(".git").exists())
        .unwrap_or(dir)
}

// Codex は承認後に権限が広がり得るため、読み取り専用として共有しない。
pub fn lease(cwd: &std::path::Path, provider: Provider) -> std::io::Result<Option<Lease>> {
    if matches!(provider, Provider::Pi | Provider::Sakana) {
        return Ok(None);
    }
    let dir = cwd.canonicalize()?;
    let root = lease_root(&dir);
    let file = std::fs::File::open(root)?;
    file.try_lock().map_err(|e| {
        std::io::Error::other(format!("同一作業場所で実行中、またはロック不可: {e}"))
    })?;
    Ok(Some(Lease(file)))
}
#[test]
fn workspace_excludes_second_writer_but_allows_readers() {
    let dir = std::env::temp_dir().join(format!("agent-lock-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(dir.join(".git")).unwrap();
    let lock = lease(&dir, Provider::Fx).unwrap();
    assert!(lease(&dir.join(".git"), Provider::Codex).is_err());
    assert!(lease(&dir, Provider::Pi).is_ok());
    drop(lock);
    assert!(lease(&dir, Provider::Fx).is_ok());
    std::fs::remove_dir_all(dir).unwrap();
}
