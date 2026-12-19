use crate::{Role, attachment::Attachment};
use serde_json::Value;
use std::{collections::VecDeque, error::Error, io};

pub type BackendResult<T> = Result<T, Box<dyn Error>>;
pub type Abort = Box<dyn FnOnce() -> io::Result<()> + Send + Sync>;
pub type Events<'a> = dyn FnMut(PromptEvent<'_>) -> io::Result<()> + 'a;
pub type Permissions<'a> = dyn FnMut(&PermissionRequest) -> io::Result<Option<usize>> + 'a;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub resume: bool,
    pub fork: bool,
    pub images: bool,
    pub permissions: bool,
    pub models: bool,
    pub quota: bool,
}

pub struct PromptCancel(pub Abort);
impl PromptCancel {
    pub fn send(self) -> io::Result<()> {
        (self.0)()
    }
}

pub trait AgentBackend: Send {
    fn id(&self) -> &str;
    fn capabilities(&self) -> Capabilities;
    fn prompt(
        &mut self,
        message: &str,
        images: Vec<Value>,
        on_event: &mut Events<'_>,
        on_permission: &mut Permissions<'_>,
    ) -> BackendResult<bool>;
    fn abort_handle(&self) -> Abort;
    fn close(self: Box<Self>) -> BackendResult<()>;
    fn list_sessions(&mut self) -> BackendResult<Vec<SessionInfo>> {
        Ok(Vec::new())
    }
    fn switch_session(&mut self, _target: Option<String>) -> BackendResult<SessionHistory> {
        Err("会話の再開には対応していません".into())
    }
    fn set_model(&mut self, _id: &str) -> BackendResult<ModelOptions> {
        Err("モデル変更には対応していません".into())
    }
    fn fork(&mut self, _source: &str) -> BackendResult<String> {
        Err("分岐には対応していません".into())
    }
}

pub fn connect(
    log: Option<std::fs::File>,
    instructions: Option<String>,
    target: Option<String>,
) -> BackendResult<(Box<dyn AgentBackend>, SessionHistory)> {
    let (session, history) = crate::fx::FxSession::connect(log, instructions, target)?;
    Ok((Box::new(session), history))
}

#[derive(Debug)]
pub enum PromptRejected {
    // 受理されなかった依頼だけを、履歴のターン番号から除く。
    BeforeTurn(String),
    AfterStart(String),
}

impl std::fmt::Display for PromptRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BeforeTurn(text) | Self::AfterStart(text) => f.write_str(text),
        }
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

#[derive(Clone)]
pub struct PermissionRequest {
    pub description: String,
    pub options: Vec<(String, String)>,
}

impl PermissionRequest {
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

    pub fn selected_id(&self, index: usize) -> Option<&str> {
        self.options.get(index).map(|(id, _)| id.as_str())
    }
}

pub(crate) fn terminal_text(text: &str) -> String {
    let mut safe = String::new();
    for ch in text.chars() {
        if ch.is_control()
            || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            safe.extend(ch.escape_default());
        } else {
            safe.push(ch);
        }
    }
    safe
}

pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub updated_at: Option<i64>,
}

pub struct HistoryMessage {
    pub role: Role,
    pub text: String,
    pub markers: Vec<usize>,
    pub attachments: Vec<Attachment>,
    pub message_id: Option<String>,
}

pub struct ModelOptions {
    pub current: String,
    pub choices: Vec<String>,
}

#[derive(Default)]
pub struct SessionHistory {
    pub model: Option<ModelOptions>,
    pub messages: Vec<HistoryMessage>,
    pub tools: VecDeque<ToolUpdate>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Provider {
    #[default]
    Fx,
    Pi,
    Sakana,
    Codex,
}
impl Provider {
    pub fn connect_external(
        self,
        target: Option<String>,
    ) -> BackendResult<(Box<dyn AgentBackend>, SessionHistory)> {
        match self {
            Self::Fx => Err("fx は既存の接続を使ってください".into()),
            Self::Pi => crate::pi::connect(target),
            Self::Sakana => crate::sakana::connect(target),
            Self::Codex => crate::codex::connect(target),
        }
    }

    pub const ALL: &[Self] = &[Self::Fx, Self::Pi, Self::Sakana, Self::Codex];
    pub fn label(self) -> &'static str {
        match self {
            Self::Fx => "fx",
            Self::Pi => "Pi",
            Self::Sakana => "Sakana",
            Self::Codex => "Codex",
        }
    }
    pub fn next(self) -> Self {
        Self::ALL[(Self::ALL.iter().position(|p| *p == self).unwrap() + 1) % Self::ALL.len()]
    }
    pub fn key(self, id: &str) -> String {
        if self == Self::Fx {
            id.to_owned()
        } else {
            format!("{}:{id}", self.label())
        }
    }
    pub fn split(key: &str) -> io::Result<(Self, &str)> {
        let (provider, id) = match key.split_once(':') {
            None => (Self::Fx, key),
            Some((label, id)) => {
                let p = Self::ALL
                    .iter()
                    .copied()
                    .find(|p| *p != Self::Fx && p.label() == label)
                    .ok_or_else(|| io::Error::other("不明な接続先です"))?;
                (p, id)
            }
        };
        if id.is_empty()
            || id.len() > 180
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err(io::Error::other("不正なセッション ID です"));
        }
        Ok((provider, id))
    }
}

#[test]
fn session_keys_never_fall_back_to_another_provider() {
    for &p in Provider::ALL {
        assert_eq!(Provider::split(&p.key("same")).unwrap(), (p, "same"));
    }
    for key in ["Pi:../bad", "Other:id", "Pi:", "fx:id"] {
        assert!(Provider::split(key).is_err());
    }
}
