use super::{
    Color, Composer, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, Line, Modifier, Paragraph,
    Rect, Span, Style, panel_lines, state_dir, terminal_text, workspace_panel, write_private_state,
};
use crate::prop_review::{self, Answer, Review};
use crate::{
    Message, Role,
    backend::Provider,
    workflow::{Assignments, Handoff},
};
use ratatui::Frame;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

struct RequestDraft {
    route: Option<Handoff>,
    session: String,
    prompt: String,
    note: Composer,
    confirming: bool,
    top: usize,
}

impl RequestDraft {
    fn text(&self) -> String {
        if self.note.text.trim().is_empty() {
            self.prompt.clone()
        } else {
            format!("{}\n\n追記: {}", self.prompt, self.note.text.trim())
        }
    }
}

pub(super) struct SendCheck {
    root: PathBuf,
    session: String,
    proposal: String,
    digest: String,
}
impl SendCheck {
    pub(super) fn validate(&self, session: &str, text: &str) -> io::Result<()> {
        let review = Review::reopen(&self.root, &self.proposal)?;
        if self.session != session || review.fingerprint(&self.root, text)? != self.digest {
            return Err(io::Error::other("送信先または承認範囲が変わりました"));
        }
        Ok(())
    }
}

pub(super) struct TurnRecord {
    pub cancelled: bool,
    pub diff: Option<String>,
    pub log: String,
}

const RECORD_LIMIT: usize = 2 * 1024 * 1024;

struct TurnLink {
    path: PathBuf,
    data: serde_json::Value,
}

impl TurnLink {
    fn save(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.data)?;
        if bytes.len() > RECORD_LIMIT {
            return Err(io::Error::other("ターン記録が保存上限を超えました"));
        }
        write_private_state(&self.path, &bytes)
    }

    fn result(&self) -> &str {
        self.data["result"]
            .as_str()
            .filter(|text| !text.is_empty())
            .unwrap_or("動作未確認")
    }
}

fn turn<'a>(
    session: &str,
    messages: &'a [Message],
    index: usize,
) -> io::Result<(PathBuf, usize, &'a str)> {
    let history = messages
        .get(..=index)
        .ok_or_else(|| io::Error::other("発言がありません"))?;
    let mut users = history.iter().filter(|m| m.role == Role::User);
    let prompt = users
        .next_back()
        .ok_or_else(|| io::Error::other("依頼がありません"))?;
    let number = users.count() + 1;
    let path = super::comment_path(session)?.with_extension(format!("turn-{number}.json"));
    Ok((path, number, &prompt.text))
}

#[derive(Default)]
pub(super) struct ReviewPane {
    root: PathBuf,
    linked: Option<TurnLink>,
    plan: Option<TurnLink>,
    record_top: Option<usize>,
    evidence: Option<Composer>,
    detail_top: usize,
    proposals: Vec<(String, String)>,
    review: Option<Review>,
    selected: usize,
    proposal_row: usize,
    editor: Option<(bool, Composer)>,
    request: Option<RequestDraft>,
    paused: Option<RequestDraft>,
    dirty: bool,
    saving: bool,
    discard: bool,
    notice: Option<String>,
    link_write_blocked: bool,
    lookup: Option<mpsc::Receiver<(Option<String>, io::Result<String>)>>,
}

fn link_path(root: &Path, name: &str) -> io::Result<PathBuf> {
    let mut hash = DefaultHasher::new();
    root.hash(&mut hash);
    Ok(state_dir()?
        .join("prop-review")
        .join(format!("{:016x}-{name}.json", hash.finish())))
}

impl ReviewPane {
    pub(super) fn send_check(&self, text: &str) -> io::Result<SendCheck> {
        let review = self
            .review
            .as_ref()
            .ok_or_else(|| io::Error::other("提案がありません"))?;
        let draft = self
            .request
            .as_ref()
            .ok_or_else(|| io::Error::other("依頼がありません"))?;
        Ok(SendCheck {
            root: self.root.clone(),
            proposal: review.name.clone(),
            session: draft.session.clone(),
            digest: review.fingerprint(&self.root, text)?,
        })
    }

    pub(super) fn link_turn(
        &self,
        session: &str,
        messages: &[Message],
        index: usize,
        record: TurnRecord,
    ) -> io::Result<()> {
        let (path, number, prompt) = turn(session, messages, index)?;
        let review = self
            .review
            .as_ref()
            .ok_or_else(|| io::Error::other("提案がありません"))?;
        let digest = review.fingerprint(&self.root, prompt)?;
        let mut data = serde_json::json!({
            "cwd": std::env::current_dir()?, "root": self.root, "session": session, "turn": number,
            "proposal": format!("prop-review-tmp/{}/proposal.txt", review.name),
            "digest": digest, "selected": self.selected,
            "cancelled":record.cancelled,"diff":record.diff,"log":record.log.chars().take(16000).collect::<String>(),
        });
        if serde_json::to_vec(&data)?.len() > RECORD_LIMIT - 65536 {
            data["diff"] = "比較不能: 記録が上限を超えました".into();
        }
        let route = self.request.as_ref().and_then(|d| d.route.as_ref());
        if let Some(route) = route {
            data["stage"] = route.stage.label().into();
            data["from"] = serde_json::to_value(&route.source)?;
        }
        if let Some(plan) = &self.plan
            && route.is_none()
        {
            data["from"] = serde_json::json!([plan.data["session"], plan.data["turn"]]);
            data["stage"] = if review.approved() {
                "実装"
            } else {
                "計画"
            }
            .into();
        }
        TurnLink { path, data }.save()?;
        if let Some(link) = self
            .plan
            .as_ref()
            .or_else(|| route.and(self.linked.as_ref()))
        {
            let bytes = std::fs::File::open(&link.path)?.take(RECORD_LIMIT as u64 + 1);
            let mut data: serde_json::Value = serde_json::from_reader(bytes)?;
            if data["digest"] != link.data["digest"] {
                return Err(io::Error::other("引き継ぎ元の版が変わりました"));
            }
            data["to"] = serde_json::json!([session, number]);
            TurnLink {
                path: link.path.clone(),
                data,
            }
            .save()?;
        }
        Ok(())
    }

    pub(super) fn from_turn(session: &str, messages: &[Message], index: usize) -> io::Result<Self> {
        let (_, number, prompt) = turn(session, messages, index)?;
        let path = super::saved_path(session, &format!("turn-{number}.json"))?;
        let mut bytes = Vec::new();
        std::fs::File::open(&path)?
            .take(RECORD_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        let mismatch = || io::Error::other("依頼と提案の版が一致しません");
        if bytes.len() > RECORD_LIMIT {
            return Err(mismatch());
        }
        let data: serde_json::Value = serde_json::from_slice(&bytes)?;
        let cwd = std::env::current_dir()?;
        let root = crate::ael::git_root(&cwd)?;
        if data["cwd"] != serde_json::to_value(cwd)?
            || data["root"] != serde_json::to_value(&root)?
            || data["session"] != session
            || data["turn"] != number
        {
            return Err(mismatch());
        }
        let name = data["proposal"]
            .as_str()
            .and_then(|s| s.strip_prefix("prop-review-tmp/"))
            .and_then(|s| s.strip_suffix("/proposal.txt"))
            .ok_or_else(mismatch)?;
        let mut review = Review::reopen(&root, name)?;
        if data["digest"] != review.fingerprint(&root, prompt)? {
            return Err(mismatch());
        }
        let notice = review
            .load_links(&root, &link_path(&root, name)?)
            .err()
            .map(|e| e.to_string());
        let selected =
            (data["selected"].as_u64().unwrap_or_default() as usize).min(review.items.len() - 1);
        Ok(Self {
            root,
            selected,
            notice,
            review: Some(review),
            linked: Some(TurnLink { path, data }),
            ..Self::default()
        })
    }

    pub(super) fn restore_selection(&mut self, previous: &Self) {
        if let (Some(link), Some(old)) = (&self.linked, &previous.linked)
            && link.path == old.path
            && link.data["digest"] == old.data["digest"]
        {
            self.selected = previous.selected;
            self.detail_top = previous.detail_top;
        }
    }

    pub(super) fn peer(&self, back: bool) -> Option<(String, usize)> {
        let pair = &self.linked.as_ref()?.data[if back { "from" } else { "to" }];
        Some((
            pair[0].as_str()?.to_owned(),
            pair[1].as_u64()?.try_into().ok()?,
        ))
    }

    pub(super) fn inspecting(&self) -> bool {
        self.request.is_none()
            && self.linked.is_some()
            && self.record_top.is_none()
            && self.evidence.is_none()
            && !self.waiting()
    }

    pub(super) fn spec_key(&self) -> Option<String> {
        self.review.as_ref()?.links.get(&self.selected).cloned()
    }

    pub(super) fn question(&self) -> Option<String> {
        let review = self.review.as_ref()?;
        let link = self.linked.as_ref()?;
        Some(format!(
            "提案 {} · 項目 {}\n{}\n確認結果: {}\n\n",
            review.name,
            self.selected + 1,
            super::sticky::quoted(&review.items[self.selected].topic),
            link.result()
        ))
    }

    pub(super) fn reload(&mut self) {
        *self = Self::default();
        self.notice = (|| -> io::Result<()> {
            self.root = crate::ael::git_root(&std::env::current_dir()?)?;
            self.proposals = prop_review::list(&self.root)?;
            Ok(())
        })()
        .err()
        .map(|err| err.to_string());
    }

    fn refresh_list(&mut self) {
        let plan = self.plan.take();
        self.reload();
        self.plan = plan;
    }

    pub(super) fn waiting(&self) -> bool {
        self.lookup.is_some()
    }

    pub(super) fn poll(&mut self) {
        let Some(lookup) = &self.lookup else {
            return;
        };
        match lookup.try_recv() {
            Ok((key, result)) => {
                self.lookup = None;
                self.notice = Some(match result {
                    Ok(summary) => match key.map_or(Ok(()), |key| self.save_link(Some(key))) {
                        Ok(()) => summary,
                        Err(err) => format!("関連付けの保存に失敗: {err}"),
                    },
                    Err(err) => format!("AEL: {err}"),
                });
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(_) => {
                self.lookup = None;
                self.notice = Some("AEL の取得が中断されました".into());
            }
        }
    }

    fn inspect(&mut self, key: String, link: bool) {
        let root = self.root.clone();
        let (sender, receiver) = mpsc::channel();
        self.lookup = Some(receiver);
        std::thread::spawn(move || {
            let result = crate::ael::entity_summary(&root, &key);
            let _ = sender.send((link.then_some(key), result));
        });
    }

    fn save_link(&mut self, key: Option<String>) -> io::Result<()> {
        if self.link_write_blocked {
            return Err(io::Error::other(
                "読み込めなかった既存の関連付けは上書きしません",
            ));
        }
        let review = self
            .review
            .as_mut()
            .ok_or_else(|| io::Error::other("提案が開いていません"))?;
        let previous = match key {
            Some(key) => review.links.insert(self.selected, key),
            None => review.links.remove(&self.selected),
        };
        let result = link_path(&self.root, &review.name).and_then(|path| {
            review
                .encode_links(&self.root)
                .and_then(|data| write_private_state(&path, &data))
        });
        if result.is_err() {
            if let Some(key) = previous {
                review.links.insert(self.selected, key);
            } else {
                review.links.remove(&self.selected);
            }
        }
        result
    }

    pub(super) fn paste(&mut self, text: &str) {
        let input = if let Some(input) = &mut self.evidence {
            Some(input)
        } else {
            match &mut self.request {
                Some(draft) if !draft.confirming => Some(&mut draft.note),
                Some(_) => None,
                None => self.editor.as_mut().map(|(_, input)| input),
            }
        };
        if let Some(input) = input {
            let text: String = text
                .chars()
                .take(4096)
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            if input.text.len() + text.len() <= 8192 {
                input.paste(&text);
            }
        }
    }

    pub(super) fn move_selection(&mut self, down: bool, step: usize) {
        if self.evidence.is_some()
            || self.request.is_some()
            || self.editor.is_some()
            || self.saving
            || self.waiting()
        {
            return;
        }
        let n = self
            .review
            .as_ref()
            .map_or(self.proposals.len(), |review| review.items.len());
        self.selected = if down {
            self.selected.saturating_add(step).min(n.saturating_sub(1))
        } else {
            self.selected.saturating_sub(step)
        };
        self.detail_top = 0;
        self.discard = false;
        self.notice = None;
    }

    pub(super) fn has_request(&self) -> bool {
        self.request.is_some()
    }

    pub(super) fn failed(&mut self, error: &str) {
        if let Some(draft) = &mut self.request {
            draft.confirming = false;
        }
        self.notice = Some(format!("送信できません: {error}"));
    }

    fn needs_review(&self) -> bool {
        self.linked
            .as_ref()
            .is_some_and(|link| link.data["stage"] == "計画")
    }

    pub(super) fn handoff(&mut self, session: &str, owners: &Assignments) {
        if self.editor.is_some()
            || self.evidence.is_some()
            || self.record_top.is_some()
            || self.waiting()
            || self.saving
        {
            return;
        }
        if let Some(draft) = self.paused.take() {
            self.request = Some(draft);
            self.notice = None;
            return;
        }
        self.notice = (|| -> io::Result<()> {
            let Some(review) = self.review.as_ref().filter(|r| r.saved) else {
                return Ok(());
            };
            let current = Provider::split(session)?.0;
            if !matches!(current, Provider::Fx | Provider::Pi) {
                return Err(io::Error::other("引き継ぎは fx と Pi のみ対応しています"));
            }
            if self.needs_review() {
                let proposals = prop_review::list(&self.root)?;
                let plan = self.linked.take();
                *self = Self {
                    plan,
                    root: self.root.clone(),
                    proposals,
                    ..Self::default()
                };
                return Ok(());
            }
            let origin = self.linked.as_ref().or(self.plan.as_ref());
            let source = origin.and_then(|l| {
                Some((
                    l.data["session"].as_str()?.to_owned(),
                    l.data["turn"].as_u64()? as usize,
                ))
            });
            let previous = origin
                .and_then(|l| l.data["stage"].as_str())
                .unwrap_or_default();
            let route = Handoff::new(review, &self.root, source, previous, current, owners)?;
            let prompt = route
                .prompt(review, &self.root, None, None)
                .unwrap_or_else(|err| err.to_string());
            self.request = Some(RequestDraft {
                route: Some(route),
                session: session.into(),
                prompt,
                note: Composer::default(),
                confirming: false,
                top: 0,
            });
            Ok(())
        })()
        .err()
        .map(|e| e.to_string());
    }

    pub(super) fn destination(&self, session: &str) -> Option<Provider> {
        let draft = self.request.as_ref()?;
        let target = draft.route.as_ref()?.target;
        (!draft.confirming
            && draft.session == session
            && target != Provider::split(session).ok()?.0)
            .then_some(target)
    }

    pub(super) fn retarget(&mut self, session: &str) {
        if let Some(draft) = &mut self.request {
            draft.session = session.into();
            draft.confirming = false;
            self.notice = Some("接続しました。内容を再確認してください".into());
        }
    }

    pub(super) fn request_key(
        &mut self,
        key: KeyEvent,
        session: &str,
        width: u16,
        owners: &mut Assignments,
    ) -> Option<String> {
        let review = self.review.as_ref()?;
        let draft = self.request.as_mut()?;
        self.notice = None;
        if let Some(route) = &mut draft.route {
            let current = Provider::split(session).ok()?.0;
            let changed = if key.kind == KeyEventKind::Press {
                match (key.code, key.modifiers) {
                    (KeyCode::Tab, _) => {
                        route.assign(owners);
                        true
                    }
                    (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                        route.advance(current, owners);
                        true
                    }
                    (KeyCode::Char(c @ ('o' | 'r' | 'd' | 'v')), KeyModifiers::CONTROL) => {
                        let i = "ordv".find(c)?;
                        route.include[i] = !route.include[i];
                        true
                    }
                    _ => false,
                }
            } else {
                false
            };
            if changed
                || key.code == KeyCode::Enter
                || (draft.confirming && key.code == KeyCode::Char('s'))
            {
                if changed {
                    draft.confirming = false;
                }
                let field =
                    |name: &str| self.linked.as_ref().or(self.plan.as_ref())?.data[name].as_str();
                match route.prompt(review, &self.root, field("diff"), field("result")) {
                    Ok(prompt) if changed => {
                        draft.prompt = prompt;
                        draft.top = 0;
                        return None;
                    }
                    Ok(prompt)
                        if prompt == draft.prompt
                            && route.target == current
                            && draft.session == session => {}
                    Ok(prompt) => {
                        draft.prompt = prompt;
                        self.failed("宛先または内容が変わりました");
                        return None;
                    }
                    Err(err) => {
                        draft.confirming = false;
                        if changed {
                            draft.prompt.clear();
                        }
                        self.notice = Some(err.to_string());
                        return None;
                    }
                }
            }
        }
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) if draft.confirming => draft.confirming = false,
            (KeyCode::Esc, _) if draft.route.is_some() => {
                self.paused = self.request.take();
                self.notice = Some("送信を取消 · H で下書きを再開 · 画面を離れると破棄".into());
            }
            (KeyCode::Esc, _) => self.request = None,
            (KeyCode::PageUp, _) => draft.top = draft.top.saturating_sub(5),
            (KeyCode::PageDown, _) => draft.top = draft.top.saturating_add(5),
            (KeyCode::Enter, KeyModifiers::NONE)
                if !draft.confirming && key.kind == KeyEventKind::Press =>
            {
                draft.confirming = true;
                draft.top = 0;
            }
            (KeyCode::Char('s'), KeyModifiers::NONE)
                if draft.confirming && key.kind == KeyEventKind::Press =>
            {
                if session != draft.session {
                    self.failed("送信先が変わりました");
                } else {
                    if draft.route.is_some() {
                        return Some(draft.text());
                    }
                    match review.request(&self.root) {
                        Ok(prompt) if prompt == draft.prompt => return Some(draft.text()),
                        Ok(_) => self.failed("依頼内容が変わりました"),
                        Err(err) => self.failed(&err.to_string()),
                    }
                }
            }
            _ if !draft.confirming
                && (draft.note.text.len() < 8192
                    || matches!(key.code, KeyCode::Backspace | KeyCode::Delete)) =>
            {
                draft.note.edit(key, width)
            }
            _ => {}
        }
        None
    }

    pub(super) fn key(&mut self, key: KeyEvent, width: u16, session: Option<&str>) -> bool {
        if self.waiting() {
            return false;
        }
        if let Some(link) = &mut self.linked {
            if let Some(top) = &mut self.record_top {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('t') => self.record_top = None,
                    KeyCode::PageDown => *top = top.saturating_add(6),
                    KeyCode::PageUp => *top = top.saturating_sub(6),
                    KeyCode::Char('j') | KeyCode::Down => *top = top.saturating_add(1),
                    KeyCode::Char('k') | KeyCode::Up => *top = top.saturating_sub(1),
                    _ => {}
                }
                return false;
            }
            if let Some(input) = &mut self.evidence {
                match key.code {
                    KeyCode::Esc => self.evidence = None,
                    KeyCode::Enter
                        if key.modifiers.is_empty() && key.kind == KeyEventKind::Press =>
                    {
                        let previous = link.data["result"].take();
                        link.data["result"] = input.text.trim().into();
                        match link.save() {
                            Ok(()) => {
                                self.evidence = None;
                                self.detail_top = 0;
                                self.notice = None;
                            }
                            Err(err) => {
                                link.data["result"] = previous;
                                self.notice = Some(err.to_string());
                            }
                        }
                    }
                    _ if input.text.len() < 8192
                        || matches!(key.code, KeyCode::Backspace | KeyCode::Delete) =>
                    {
                        input.edit(key, width)
                    }
                    _ => {}
                }
                return false;
            }
            match key.code {
                KeyCode::Esc => {
                    *self = Self::default();
                    return true;
                }
                KeyCode::Char('t') => {
                    self.record_top = Some(0);
                    return false;
                }
                KeyCode::Char('v') => {
                    let text = link.data["result"].as_str().unwrap_or_default().to_owned();
                    self.evidence = Some(Composer {
                        cursor: text.len(),
                        text,
                        ..Composer::default()
                    });
                    return false;
                }
                KeyCode::Char('y') => return false,
                _ => {}
            }
        }
        if let Some((link, input)) = &mut self.editor {
            match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => self.editor = None,
                (KeyCode::Enter, KeyModifiers::NONE) => {
                    let value = input.text.trim().to_owned();
                    let link = *link;
                    self.editor = None;
                    if link {
                        if value.is_empty() {
                            self.notice = Some(match self.save_link(None) {
                                Ok(()) => "関連付けを外しました".into(),
                                Err(err) => err.to_string(),
                            });
                        } else if value.len() > 256
                            || !value
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
                        {
                            self.notice =
                                Some("AEL の仕様 ID を kind.id の形式で指定してください".into());
                        } else {
                            self.inspect(value, true);
                        }
                    } else if !value.is_empty()
                        && let Some(review) = &mut self.review
                    {
                        review.items[self.selected].answer = Answer::ChangeRequested(value);
                        self.dirty = true;
                    }
                }
                _ if !matches!(key.code, KeyCode::Enter | KeyCode::Char('j') if key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::CONTROL))
                    && (input.text.len() < 8192
                        || matches!(key.code, KeyCode::Backspace | KeyCode::Delete)) =>
                {
                    input.edit(key, width)
                }
                _ => {}
            }
            return false;
        }
        if !key.modifiers.is_empty() {
            return false;
        }
        if self.saving {
            match key.code {
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    if let Some(review) = &mut self.review {
                        self.notice = Some(match review.save(&self.root) {
                            Ok(()) => {
                                self.dirty = false;
                                "proposal.review.txt に保存しました。モデルには送信していません。"
                                    .into()
                            }
                            Err(err) => format!("保存できません: {err}"),
                        });
                    }
                    self.saving = false;
                }
                KeyCode::Esc => self.saving = false,
                _ => {}
            }
            return false;
        }
        if !matches!(key.code, KeyCode::Esc) {
            self.discard = false;
        }
        match key.code {
            KeyCode::PageDown => self.detail_top = self.detail_top.saturating_add(3),
            KeyCode::PageUp => self.detail_top = self.detail_top.saturating_sub(3),
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(true, 1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(false, 1),
            KeyCode::Esc if self.review.is_none() => return true,
            KeyCode::Esc if self.dirty && !self.discard => self.discard = true,
            KeyCode::Esc => {
                self.review = None;
                self.dirty = false;
                self.discard = false;
                let row = self.proposal_row;
                self.refresh_list();
                self.selected = row.min(self.proposals.len().saturating_sub(1));
            }
            KeyCode::Enter if self.review.is_none() && key.kind == KeyEventKind::Press => {
                self.paused = None;
                if let Some((name, _)) = self.proposals.get(self.selected) {
                    match Review::open(&self.root, name) {
                        Ok(mut review) => {
                            self.notice = link_path(&self.root, name)
                                .and_then(|path| review.load_links(&self.root, &path))
                                .err()
                                .map(|err| format!("関連付けの読み込み: {err}"));
                            self.link_write_blocked = self.notice.is_some();
                            self.detail_top = 0;
                            self.review = Some(review);
                            self.proposal_row = self.selected;
                            self.selected = 0;
                        }
                        Err(err) => self.notice = Some(err.to_string()),
                    }
                }
            }
            KeyCode::Char('y') if key.kind == KeyEventKind::Press => {
                if let Some(review) = self.review.as_ref().filter(|review| review.saved) {
                    self.notice = match session {
                        None => Some("接続中の会話が待機状態のときに使えます".into()),
                        Some(session) => match review.request(&self.root) {
                            Ok(prompt) => {
                                self.request = Some(RequestDraft {
                                    route: None,
                                    session: session.into(),
                                    prompt,
                                    note: Composer::default(),
                                    confirming: false,
                                    top: 0,
                                });
                                None
                            }
                            Err(err) => Some(err.to_string()),
                        },
                    };
                }
            }
            KeyCode::Char('r') if self.review.is_none() => self.refresh_list(),
            KeyCode::Char('o') if key.kind == KeyEventKind::Press => {
                if let Some(key) = self
                    .review
                    .as_ref()
                    .and_then(|review| review.links.get(&self.selected))
                    .cloned()
                {
                    self.notice = None;
                    self.inspect(key, false);
                }
            }
            KeyCode::Char(action @ ('a' | 'r' | 'x' | 'c' | 'l' | 's'))
                if key.kind == KeyEventKind::Press =>
            {
                if let Some(review) = &mut self.review
                    && !review.saved
                {
                    self.notice = None;
                    let item = &mut review.items[self.selected];
                    match action {
                        'a' | 'r' | 'x' => {
                            item.answer = match action {
                                'a' => Answer::Approved,
                                'r' => Answer::Rejected,
                                _ => Answer::Pending,
                            };
                            self.dirty = true;
                        }
                        'c' | 'l' => {
                            let text = match (action, &item.answer) {
                                ('c', Answer::ChangeRequested(text)) => text.clone(),
                                ('l', _) => review
                                    .links
                                    .get(&self.selected)
                                    .cloned()
                                    .unwrap_or_default(),
                                _ => String::new(),
                            };
                            self.editor = Some((
                                action == 'l',
                                Composer {
                                    cursor: text.len(),
                                    text,
                                    ..Composer::default()
                                },
                            ));
                        }
                        's' => self.saving = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        false
    }

    pub(super) fn render(&mut self, frame: &mut Frame, area: Rect, focus: Style) {
        let block = workspace_panel(if let Some(link) = &self.linked {
            format!("提案の確認 · ターン {}", link.data["turn"])
        } else if let Some(plan) = &self.plan {
            format!("計画の再レビュー · ターン {}", plan.data["turn"])
        } else {
            "提案レビュー · prop-review".to_owned()
        });
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let (width, height) = (usize::from(inner.width).max(1), usize::from(inner.height));
        let mut lines = Vec::new();
        if let (Some(top), Some(link)) = (&mut self.record_top, &self.linked) {
            let state = if link.data["cancelled"] == true {
                "中止"
            } else {
                "完了"
            };
            lines.extend(panel_lines(&format!("ターン差分 · {state} · j/k 移動 · Esc 戻る\n同時編集を含む · 現在の状態とは異なります"),width));
            let body = format!(
                "動作確認: {}\nツール記録: {}\n{}",
                link.result(),
                link.data["log"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("記録なし"),
                link.data["diff"].as_str().unwrap_or("比較不能: 記録なし")
            );
            let body: Vec<_> = body
                .lines()
                .flat_map(|row| {
                    let color = if row.starts_with('+') {
                        Color::Green
                    } else if row.starts_with('-') {
                        Color::Red
                    } else {
                        Color::Reset
                    };
                    panel_lines(&terminal_text(row), width)
                        .map(move |line| line.style(Style::default().fg(color)))
                        .collect::<Vec<_>>()
                })
                .collect();
            let room = height.saturating_sub(lines.len());
            *top = (*top).min(body.len().saturating_sub(room));
            lines.extend(body.into_iter().skip(*top).take(room));
            frame.render_widget(Paragraph::new(lines), inner);
            return;
        }
        if let Some(draft) = &mut self.request {
            lines.extend(panel_lines(
                if draft.confirming {
                    "送信確認 · s 送信 / Esc 編集 / PgUp・PgDn"
                } else {
                    "下書き · Enter 確認 / Esc 取消 / PgUp・PgDn"
                },
                width,
            ));
            if let Some(route) = &draft.route {
                let mark = |i: usize| if route.include[i] { "+" } else { "-" };
                lines.extend(panel_lines(
                    &format!(
                        "{} → {} · {}",
                        route.stage.label(),
                        route.target.label(),
                        terminal_text(&route.cwd.to_string_lossy())
                    ),
                    width,
                ));
                if !draft.confirming {
                    lines.extend(panel_lines(
                        &format!(
                            "Tab 担当 · Ctrl+n 工程 · Ctrl+\no{}依頼 r{}提案・判定 d{}差分 v{}確認",
                            mark(0),
                            mark(1),
                            mark(2),
                            mark(3)
                        ),
                        width,
                    ));
                }
            }
            lines.extend(panel_lines(
                &format!(
                    "宛先: {}",
                    if draft.route.as_ref().is_some_and(
                        |r| Provider::split(&draft.session).is_ok_and(|(p, _)| p != r.target)
                    ) {
                        "新規 · Enter 接続のみ".to_owned()
                    } else {
                        terminal_text(&draft.session)
                    }
                ),
                width,
            ));
            if let Some(notice) = &self.notice {
                lines.extend(panel_lines(&terminal_text(notice), width));
            }
            if !draft.confirming {
                let note = &draft.note;
                let edit = format!(
                    "追記: {}▏{}",
                    &note.text[..note.cursor],
                    &note.text[note.cursor..]
                );
                let edit = edit
                    .lines()
                    .map(terminal_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                let rows: Vec<_> = panel_lines(&edit, width).collect();
                let cursor = rows
                    .iter()
                    .rposition(|row| row.to_string().contains('▏'))
                    .unwrap_or(0);
                let count = (height / 3).max(1);
                lines.extend(
                    rows.into_iter()
                        .skip((cursor + 1).saturating_sub(count))
                        .take(count),
                );
            }
            let text = if draft.confirming {
                draft.text()
            } else {
                draft.prompt.clone()
            };
            let text = text
                .lines()
                .map(terminal_text)
                .collect::<Vec<_>>()
                .join("\n");
            let body: Vec<_> = panel_lines(&text, width).collect();
            let room = height.saturating_sub(lines.len());
            draft.top = draft.top.min(body.len().saturating_sub(room));
            lines.extend(body.into_iter().skip(draft.top).take(room));
            frame.render_widget(Paragraph::new(lines), inner);
            return;
        }
        let mut details = Vec::new();
        let labels: Vec<_> = if let Some(review) = &self.review {
            let bold = Style::default().add_modifier(Modifier::BOLD);
            let approved = review
                .items
                .iter()
                .filter(|i| matches!(i.answer, Answer::Approved))
                .count();
            let comments = review
                .items
                .iter()
                .filter(|i| matches!(i.answer, Answer::ChangeRequested(_)))
                .count();
            let rejected = review
                .items
                .iter()
                .filter(|i| matches!(i.answer, Answer::Rejected))
                .count();
            let pending = review.items.len() - approved - comments - rejected;
            let progress = format!("{} / {}   ", self.selected + 1, review.items.len());
            let title = terminal_text(&review.title);
            lines.push(Line::from(vec![
                Span::raw(progress),
                Span::styled(title, bold.fg(Color::Cyan)),
            ]));
            lines.push(Line::from(vec![
                Span::styled(format!("承認 {approved}  "), bold.fg(Color::Green)),
                Span::styled(format!("却下 {rejected}  "), bold.fg(Color::Red)),
                Span::styled(format!("変更依頼 {comments}  "), bold.fg(Color::Yellow)),
                Span::raw(format!("未確認 {pending}")),
            ]));
            let help = if self.editor.is_some() || self.evidence.is_some() {
                ""
            } else if self.saving {
                "レビュー結果を保存しますか？ Enter / Esc"
            } else if self.discard {
                "未保存の判定を破棄: Esc をもう一度"
            } else if self.waiting() {
                "AEL の仕様を確認中…"
            } else if self.linked.is_some() {
                "t ターン差分 · D 現在 · d 仕様 · a ログ\nv 動作確認を記録 · q 再質問 · Esc 戻る\nD は HEAD 比・既存変更を含む（未追跡は除外）"
            } else if review.saved {
                if review.all_rejected() {
                    "保存済み · 全項目却下 · Esc 一覧"
                } else if review.approved() {
                    "保存済み · y この会話で続ける（実装依頼） · Esc 一覧"
                } else {
                    "保存済み · y この会話で続ける（改訂依頼） · Esc 一覧"
                }
            } else {
                "a 承認   r 却下   c 変更依頼   x 未確認\nj/k 選択  l 紐づけ  o 仕様  s 保存  Esc 戻る"
            };
            lines.extend(
                panel_lines(help, width).map(|l| l.style(Style::default().fg(Color::Cyan))),
            );
            lines.push(Line::styled(
                "─".repeat(width),
                Style::default().fg(Color::DarkGray),
            ));
            if review.saved && !review.all_rejected() {
                let action = if self.needs_review() {
                    "H 計画の再レビュー"
                } else {
                    "H 引き継ぎ"
                };
                lines.extend(panel_lines(action, width));
            }
            if let Some(link) = &self.linked {
                for (field, label) in [("from", "B 元"), ("to", "N 先")] {
                    if let Some(session) = link.data[field][0].as_str() {
                        lines.extend(panel_lines(
                            &format!(
                                "{label} {} #{}",
                                terminal_text(session),
                                link.data[field][1]
                            ),
                            width,
                        ));
                    }
                }
                details.extend(
                    panel_lines(
                        &format!("動作確認: {}", terminal_text(link.result())),
                        width,
                    )
                    .map(|l| l.style(bold.fg(Color::Yellow))),
                );
            }
            let item = &review.items[self.selected];
            if let Some(key) = review.links.get(&self.selected) {
                details.extend(panel_lines(&format!("AEL: {}", terminal_text(key)), width));
            }
            details.extend(panel_lines(&terminal_text(&item.topic), width));
            if let Answer::ChangeRequested(comment) = &item.answer {
                details.extend(
                    panel_lines(&format!("変更依頼: {}", terminal_text(comment)), width)
                        .map(|l| l.style(Style::default().fg(Color::Yellow))),
                );
            }
            review
                .items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let (label, color) = match item.answer {
                        Answer::Approved => ("承認  ", Color::Green),
                        Answer::Rejected => ("却下", Color::Red),
                        Answer::ChangeRequested(_) => ("変更依頼", Color::Yellow),
                        Answer::Pending => ("未確認", Color::Blue),
                    };
                    let marker = if i == self.selected { "›" } else { " " };
                    Line::from(vec![
                        Span::styled(format!("{marker} {:02}  ", i + 1), bold),
                        Span::styled(label, bold.fg(color)),
                    ])
                })
                .collect()
        } else {
            if self.plan.is_some() {
                lines.extend(panel_lines(
                    "この計画で作成された提案を選択してください。前の判定は引き継ぎません。",
                    width,
                ));
            }
            lines.push(Line::raw("j/k 選択 · Enter 開く · r 更新 · Esc 戻る"));
            if self.proposals.is_empty() {
                lines.push(Line::raw("未レビューの提案はありません"));
            }
            self.proposals
                .iter()
                .map(|(_, title)| Line::raw(terminal_text(title)))
                .collect()
        };
        if let Some(notice) = &self.notice {
            let safe = notice
                .lines()
                .map(terminal_text)
                .collect::<Vec<_>>()
                .join("\n");
            lines.extend(panel_lines(&safe, width).take(height.saturating_sub(lines.len() + 2)));
        }
        if let Some(input) = &self.evidence {
            lines.extend(panel_lines(
                "テスト・手動確認の結果（Enter 保存 / Esc 取消）",
                width,
            ));
            lines.extend(panel_lines(
                &format!(
                    "{}▏{}",
                    terminal_text(&input.text[..input.cursor]),
                    terminal_text(&input.text[input.cursor..])
                ),
                width,
            ));
        } else if let Some((link, input)) = &self.editor {
            lines.push(Line::raw(if *link {
                "AEL の仕様 ID（Enter: 確定 / 空欄: 解除）"
            } else {
                "変更依頼（Enter: 確定 / Esc: 取消）"
            }));
            let text = format!(
                "{}▏{}",
                &input.text[..input.cursor],
                &input.text[input.cursor..]
            );
            lines.extend(panel_lines(&text, width));
        } else {
            let room = height.saturating_sub(lines.len());
            let detail_height = (details.len() + usize::from(!details.is_empty())).min(
                room.saturating_sub(1)
                    .min((room / 2).max(room.saturating_sub(labels.len())).max(2)),
            );
            let list_height = room - detail_height;
            let top = self.selected.saturating_sub(list_height.saturating_sub(1));
            lines.extend(
                labels
                    .into_iter()
                    .enumerate()
                    .skip(top)
                    .take(list_height)
                    .map(|(i, line)| {
                        if i == self.selected {
                            line.style(focus)
                        } else {
                            line
                        }
                    }),
            );
            if detail_height > 0 {
                let count = detail_height - 1;
                self.detail_top = self.detail_top.min(details.len().saturating_sub(count));
                let title = format!(
                    "項目 {:02} · 詳細{}",
                    self.selected + 1,
                    if details.len() > count {
                        "  PgUp/PgDn"
                    } else {
                        ""
                    }
                );
                lines.push(Line::styled(
                    format!(
                        "{title} {}",
                        "─".repeat(width.saturating_sub(Span::raw(&title).width() + 1))
                    ),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
                lines.extend(details.into_iter().skip(self.detail_top).take(count));
            }
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }
}
