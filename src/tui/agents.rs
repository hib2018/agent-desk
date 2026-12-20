use super::{
    Color, Composer, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, Line, Paragraph, Rect, Style,
    panel_lines, workspace_panel,
};
use crate::{
    Role,
    agents::{Config, Desk, State},
    backend::terminal_text,
    tasks::{
        Proposal, ProposalSpec, Status,
        team::{Mode, Plan, Planning, Run},
    },
    worktrees,
};
use std::{path::PathBuf, sync::mpsc};

enum ReviewResult {
    Prepared(Vec<Result<Proposal, String>>, bool),
    Saved(Result<String, String>),
    Batch(Result<Vec<Proposal>, String>),
    BatchSaved(Result<(), String>),
}

enum AutoStep {
    Proposals(Vec<Proposal>),
    Confirm(Run),
    Armed(Run),
    Running(Run),
    Stopped(String),
}

#[derive(Default)]
pub(super) struct Pane {
    desk: Desk,
    session: String,
    mode: Mode,
    planning: Option<Planning>,
    plan: Option<Plan>,
    plan_open: bool,
    auto: Option<AutoStep>,
    pub report: Option<String>,
    selected: String,
    edit: Option<char>,
    editing_task: Option<String>,
    input: Composer,
    width: u16,
    notice: String,
    page: Option<String>,
    log: bool,
    board: Option<usize>,
    detail: Option<String>,
    proposal: Option<Proposal>,
    reviewing: Option<mpsc::Receiver<ReviewResult>>,
    summary: Option<String>,
    revising: bool,
    before_help: Option<usize>,
    scroll: usize,
    locked: bool,
    git: Option<mpsc::Receiver<Result<String, String>>>,
    create: Option<(PathBuf, String, PathBuf)>,
    approval: Option<crate::tasks::Approval>,
}
impl Pane {
    pub fn load() -> Self {
        match Desk::load() {
            Ok(desk) => Self {
                selected: desk
                    .manager
                    .agents
                    .keys()
                    .next()
                    .cloned()
                    .unwrap_or_default(),
                desk,
                ..Self::default()
            },
            Err(e) => Self {
                notice: format!("読み込み失敗・保存停止: {e}"),
                locked: true,
                ..Self::default()
            },
        }
    }
    pub fn switch_session(&mut self, session: &str) {
        self.auto = None;
        self.session = session.into();
        self.summary = None;
        self.revising = false;
        self.mode = Mode::Solo;
        self.planning = None;
        self.plan = None;
        self.plan_open = false;
        self.report = None;
    }
    pub fn status(&self) -> String {
        if let Some(step) = &self.auto {
            return match step {
                AutoStep::Running(r) if r.paused => "一時停止 · Esc → P",
                AutoStep::Running(_) => "自律実行中 · Esc → P",
                AutoStep::Stopped(_) => "自律実行停止 · Esc → P",
                _ => "実行確認 · Esc → P",
            }
            .into();
        }
        if self.plan.as_ref().is_some_and(|p| !p.registered()) {
            format!("{:?} · 計画あり Esc → P", self.mode)
        } else if self.summary.is_some() {
            "報告案あり A → b".into()
        } else if self.mode != Mode::Solo {
            format!("{:?}", self.mode)
        } else {
            String::new()
        }
    }
    pub fn prepare(&mut self, text: &str) -> Result<String, String> {
        if self.auto.is_some() || self.reviewing.is_some() {
            return Err("Esc → P で自律実行の状態を確認してください".into());
        }
        if self.mode == Mode::Solo {
            return Ok(text.to_owned());
        }
        if self.plan.as_ref().is_some_and(|p| !p.registered()) {
            return Err("Esc → P で前の計画を登録または破棄してください".into());
        }
        let (planning, prompt) = Planning::begin(self.mode, &self.session, text, &self.desk)?;
        self.planning = Some(planning);
        Ok(prompt)
    }
    pub fn finish(&mut self, reply: Option<&str>) -> Result<(), String> {
        if let Some(planning) = self.planning.take()
            && let Some(reply) = reply
            && let Some(plan) = planning.finish(&self.session, reply, &self.desk)?
        {
            self.plan = Some(plan);
        }
        Ok(())
    }
    pub fn report_sent_to_draft(&mut self) {
        self.plan_open = false;
        self.plan = None;
        self.board = None;
        self.detail = None;
        self.page = None;
        if !std::mem::take(&mut self.revising) {
            self.mode = Mode::Solo;
            self.summary = None;
        }
    }
    pub fn active(&self) -> bool {
        self.reviewing.is_some() || self.git.is_some() || self.desk.active()
    }
    pub fn waiting(&self) -> usize {
        self.desk.waiting()
    }
    pub fn poll(&mut self) {
        if let Err(e) = self.desk.poll() {
            self.notice = format!("保存失敗: {e}");
            if self.auto.is_some() {
                self.auto = Some(AutoStep::Stopped(self.notice.clone()));
            }
        } else if let (Some(AutoStep::Running(run)), Some(plan)) = (&mut self.auto, &self.plan) {
            match run.tick(plan, &self.session, &mut self.desk) {
                Ok(true) => {
                    self.auto = None;
                    self.summary = plan.report(&self.desk, &self.session).ok();
                    self.notice = "全件完了 · 報告案あり · b 下書き".into();
                }
                Ok(false) => {}
                Err(e) => {
                    self.auto = Some(AutoStep::Stopped(terminal_text(&e)));
                    self.scroll = 0;
                }
            }
        }
        if let Some(rx) = &self.reviewing {
            match rx.try_recv() {
                Ok(result) => {
                    self.reviewing = None;
                    if let Err(e) = self.review_result(result) {
                        self.notice = terminal_text(&e);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.reviewing = None;
                    self.notice = "提案処理が中断されました".into();
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.before_help.is_none()
            && self.board.is_none()
            && !self.plan_open
            && let Some(rx) = &self.git
            && let Ok(result) = rx.try_recv()
        {
            self.git = None;
            self.notice.clear();
            self.page = Some(result.unwrap_or_else(|e| e));
            self.scroll = 0;
        }
    }
    fn review_job(&mut self, run: impl FnOnce() -> ReviewResult + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        self.reviewing = Some(rx);
        self.notice = "提案を処理中…".into();
        std::thread::spawn(move || {
            let _ = tx.send(run());
        });
    }
    fn prepare_reviews(&mut self, specs: Vec<ProposalSpec>, open: bool) {
        if !specs.is_empty() {
            self.review_job(move || {
                ReviewResult::Prepared(specs.into_iter().map(ProposalSpec::prepare).collect(), open)
            });
        }
    }
    fn implementation(&mut self, id: &str) -> Result<(), String> {
        let preview = self.desk.tasks.preview(id, &self.desk.manager)?;
        self.page = Some(preview.display());
        self.approval = Some(preview);
        self.scroll = 0;
        Ok(())
    }
    fn review_result(&mut self, result: ReviewResult) -> Result<(), String> {
        self.notice.clear();
        match result {
            ReviewResult::Batch(result) => {
                let proposals = result?;
                if self.plan_open && self.plan.is_some() {
                    self.auto = Some(AutoStep::Proposals(proposals));
                }
            }
            ReviewResult::BatchSaved(result) => {
                result?;
                if self.plan_open
                    && let Some(plan) = &self.plan
                {
                    self.auto = Some(AutoStep::Confirm(
                        plan.preview_run(&self.session, &self.desk)?,
                    ));
                }
            }
            ReviewResult::Saved(result) => {
                let id = result?;
                if self.detail.as_deref() == Some(&id) {
                    self.implementation(&id)?;
                } else {
                    self.notice = format!("{id} 提案保存済み · T → Enter → a で実装確認");
                }
            }
            ReviewResult::Prepared(results, open) => {
                let mut errors = vec![];
                let mut ready = None;
                for result in results {
                    match result.and_then(|p| self.desk.tasks.link_proposal(&p).map(|_| p)) {
                        Ok(p) => {
                            if let Some(plan) = &mut self.plan {
                                plan.linked(&p);
                            }
                            if open && self.detail.as_deref() == Some(p.id()) {
                                ready = Some(p);
                            }
                        }
                        Err(e) => errors.push(e),
                    }
                }
                self.desk
                    .save()
                    .map_err(|e| format!("提案の紐付け保存失敗: {e}"))?;
                if let Some(p) = ready {
                    self.page = Some(p.display());
                    self.proposal = Some(p);
                    self.scroll = 0;
                }
                self.notice = if errors.is_empty() {
                    if open {
                        String::new()
                    } else {
                        "提案作成済み · T → Enter → a 確認".into()
                    }
                } else {
                    terminal_text(&errors.join(" / "))
                };
            }
        }
        Ok(())
    }
    fn start_owner(&mut self, id: &str) -> Result<(), String> {
        let owner = self.desk.tasks.owner(id)?;
        self.desk
            .manager
            .agents
            .get_mut(owner)
            .ok_or("担当が未登録です")?
            .start()?;
        self.selected = owner.to_owned();
        Ok(())
    }
    fn edit_task(&mut self, id: String) -> Result<(), String> {
        let draft = self.desk.tasks.draft(&id)?;
        self.detail = None;
        self.page = None;
        self.board = None;
        self.begin('t', &draft);
        self.editing_task = Some(id);
        Ok(())
    }
    fn task_action(&mut self, key: KeyCode, id: &str) -> Result<(), String> {
        let op = match key {
            KeyCode::Char('a') => {
                self.desk.tasks.ready_to_review(id, &self.desk.manager)?;
                let spec = self.desk.tasks.proposal(id, &self.desk.manager)?;
                if self.implementation(id).is_err() {
                    self.prepare_reviews(vec![spec], true);
                }
                return Ok(());
            }
            KeyCode::Char('o') => return self.start_owner(id),
            KeyCode::Char('e') => return self.edit_task(id.into()),
            KeyCode::Char('b') => {
                self.collect(id)?;
                return Ok(());
            }
            KeyCode::Char('g') => "run",
            KeyCode::Char('x') => "cancel",
            KeyCode::Char('d') => "done",
            KeyCode::Char('r') => "revise",
            _ => return Ok(()),
        };
        self.notice = self
            .desk
            .tasks
            .quick_command(op, id, &mut self.desk.manager)?;
        self.desk
            .save()
            .map_err(|e| format!("操作後の保存失敗: {e}"))?;
        if op == "run" {
            self.notice.clear();
        }
        self.completed(id);
        self.scroll = 0;
        Ok(())
    }
    fn completed(&mut self, id: &str) {
        if let Some(draft) = self.desk.tasks.completed_report(id, &self.session) {
            self.summary = Some(draft);
            self.notice.push_str(" · b 報告案を確認");
        }
    }
    fn collect(&mut self, id: &str) -> Result<(), String> {
        if self.auto.is_some() {
            return Err("P で自律実行を終了してください".into());
        }
        if self.plan.as_ref().is_some_and(|p| !p.registered()) {
            return Err("P で計画を確認してください".into());
        }
        self.report = Some(self.desk.tasks.collect(id, &self.session)?);
        Ok(())
    }
    fn job(
        &mut self,
        run: impl FnOnce() -> Result<String, String> + Send + 'static,
    ) -> Result<(), String> {
        if self.git.is_some() {
            return Err("Git 実行中です".into());
        }
        let (tx, rx) = mpsc::channel();
        self.git = Some(rx);
        self.notice = "Git …".into();
        std::thread::spawn(move || {
            let _ = tx.send(run());
        });
        Ok(())
    }
    pub fn paste(&mut self, text: &str) {
        if self.edit.is_some()
            && self.edit != Some('p')
            && self.input.text.len() + text.len() <= 65536
        {
            self.input.paste(text)
        }
    }
    fn begin(&mut self, mode: char, initial: &str) {
        self.edit = Some(mode);
        self.editing_task = None;
        self.input = Composer::default();
        self.input.paste(initial);
        self.scroll = 0;
    }
    fn submit(&mut self, mode: char) -> Result<(), String> {
        let input = self.input.text.clone();
        let text = input.trim();
        match mode {
            '+' | 'e' => {
                let v = serde_json::from_str(text).map_err(|e| e.to_string())?;
                let c = Config::parse(&v)?;
                if mode == '+' && self.desk.manager.agents.contains_key(&c.id) {
                    return Err("登録済みの ID です".into());
                }
                if mode == 'e' && self.selected != c.id {
                    return Err("ID は変更できません".into());
                }
                let id = c.id.clone();
                self.desk.manager.put(c)?;
                self.selected = id;
            }
            't' => {
                let value: serde_json::Value =
                    serde_json::from_str(text).map_err(|e| e.to_string())?;
                if self
                    .editing_task
                    .as_ref()
                    .is_some_and(|id| value["id"] != *id)
                {
                    return Err("編集中のタスク ID は変更できません".into());
                }
                self.desk.tasks.put(value, &self.desk.manager)?;
                self.notice = "タスク保存".into();
            }
            ':' if text.starts_with("collect ") => self.collect(&text[8..])?,
            ':' if text.starts_with("edit ") => return self.edit_task(text[5..].to_owned()),
            ':' if text.starts_with("show ") => {
                self.page = Some(
                    self.desk
                        .tasks
                        .detail(&text[5..])?
                        .lines()
                        .map(terminal_text)
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            ':' if text.starts_with("focus ") => {
                let id = self.desk.tasks.owner(&text[6..])?;
                if !self.desk.manager.agents.contains_key(id) {
                    return Err("担当が未登録です".into());
                }
                self.selected = id.into();
            }
            ':' if text.starts_with("approve ") => {
                if self.git.is_some() {
                    return Err("Git 完了後に確認してください".into());
                }
                self.implementation(&text[8..])?;
            }
            ':' if text.starts_with("delegate ") => {
                let draft = self.desk.tasks.delegate(&text[9..], &self.desk.manager)?;
                self.begin('t', &draft);
                return Ok(());
            }
            ':' if text.starts_with("report ") => {
                let (id, body) = self.desk.tasks.report(&text[7..], &self.desk.manager)?;
                self.selected = id;
                self.begin('i', &body);
                return Ok(());
            }
            ':' => {
                self.notice = self.desk.tasks.command(text, &mut self.desk.manager)?;
                if let Some(id) = text
                    .strip_prefix("done ")
                    .and_then(|rest| rest.split_whitespace().next())
                {
                    self.completed(id);
                }
            }
            'i' => self.desk.manager.send(&self.selected, text)?,
            'p' => {
                let a = self
                    .desk
                    .manager
                    .agents
                    .get_mut(&self.selected)
                    .ok_or("未選択")?;
                let choice = a
                    .pending
                    .as_ref()
                    .and_then(|p| p.choice(text))
                    .ok_or("番号を選択してください")?;
                a.answer(Some(choice))?;
            }
            'L' => self
                .desk
                .manager
                .limit(text.parse().map_err(|_| "並列数を入力")?)?,
            'W' => {
                let (branch, path) = text.split_once(' ').ok_or("ブランチ名 作成先")?;
                let cwd = self.cwd()?;
                self.create = Some((cwd, branch.to_string(), path.into()));
            }
            'D' => {
                if text != self.selected {
                    return Err("削除する ID を入力してください".into());
                }
                self.desk.remove(text)?;
                self.selected = self
                    .desk
                    .manager
                    .agents
                    .keys()
                    .next()
                    .cloned()
                    .unwrap_or_default();
            }
            _ => return Err("未対応の操作".into()),
        }
        let save = match mode {
            ':' => !matches!(
                text.split_whitespace().next(),
                Some("show" | "focus" | "approve" | "suggest" | "collect")
            ),
            'W' | 'L' | 'p' => false,
            _ => true,
        };
        self.edit = None;
        self.input = Composer::default();
        self.scroll = 0;
        if save && let Err(e) = self.desk.save() {
            self.notice = format!("保存失敗: {e}");
        }
        Ok(())
    }
    fn cwd(&self) -> Result<PathBuf, String> {
        self.desk
            .manager
            .agents
            .get(&self.selected)
            .map(|a| a.config.cwd.clone())
            .map_or_else(|| std::env::current_dir().map_err(|e| e.to_string()), Ok)
    }
    pub fn key(&mut self, key: KeyEvent) -> bool {
        if self.locked {
            return key.code == KeyCode::Esc;
        }
        if self.reviewing.is_some() && key.code != KeyCode::Esc {
            return false;
        }
        self.revising = false;
        self.notice.clear();
        match self.apply(key) {
            Ok(exit) => exit,
            Err(e) => {
                self.notice = terminal_text(&e);
                false
            }
        }
    }
    fn apply(&mut self, key: KeyEvent) -> Result<bool, String> {
        if key.kind != KeyEventKind::Press {
            return Ok(false);
        }
        if let Some((cwd, branch, path)) = self.create.take() {
            if key.code == KeyCode::Char('y') {
                self.job(move || worktrees::create(&cwd, &branch, &path))?
            }
            return Ok(false);
        }
        if let Some(mode) = self.edit {
            match key.code {
                KeyCode::Esc => {
                    self.edit = None;
                    self.scroll = 0;
                }
                KeyCode::Enter if key.modifiers.is_empty() => self.submit(mode)?,
                KeyCode::PageDown => self.scroll = self.scroll.saturating_add(5),
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(5),
                KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                    self.input = Composer::default()
                }
                _ => self.input.edit(key, self.width.max(4)),
            }
            return Ok(false);
        }
        if let Some(index) = &mut self.board
            && self.page.is_none()
        {
            let tasks = self.desk.tasks.board();
            let last = tasks.len().saturating_sub(1);
            match key.code {
                KeyCode::Esc => self.board = None,
                KeyCode::Char('j') | KeyCode::Down => *index = (*index + 1).min(last),
                KeyCode::Char('k') | KeyCode::Up => *index = index.saturating_sub(1),
                KeyCode::PageDown => *index = (*index + 6).min(last),
                KeyCode::PageUp => *index = index.saturating_sub(6),
                KeyCode::Char('o') if !tasks.is_empty() => {
                    let id = tasks[*index].id.clone();
                    self.start_owner(&id)?;
                }
                KeyCode::Char('e') if !tasks.is_empty() => {
                    let id = tasks[*index].id.clone();
                    self.edit_task(id)?;
                }
                KeyCode::Char('v') => self.page = Some(self.desk.tasks.list()),
                KeyCode::Enter if !tasks.is_empty() => {
                    self.detail = Some(tasks[*index].id.clone());
                    self.page = Some(String::new());
                }
                _ => {}
            }
            self.scroll = 0;
            return Ok(false);
        }
        if self.page.is_some() || self.log || self.before_help.is_some() || self.plan_open {
            match key.code {
                KeyCode::Esc | KeyCode::Char('?') if self.before_help.is_some() => {
                    self.scroll = self.before_help.take().unwrap_or_default();
                }
                KeyCode::Esc
                    if self.plan_open
                        && matches!(
                            self.auto,
                            Some(
                                AutoStep::Proposals(_) | AutoStep::Confirm(_) | AutoStep::Armed(_)
                            )
                        ) =>
                {
                    self.auto = None;
                    self.scroll = 0;
                }
                KeyCode::Char('a' | 'y' | 'g' | 'p' | 'x')
                    if self.plan_open
                        && (self.auto.is_some() || key.code == KeyCode::Char('a')) =>
                {
                    let plan = self.plan.as_ref().ok_or("計画なし")?;
                    match (key.code, self.auto.take()) {
                        (KeyCode::Char('a'), None) => {
                            if self.planning.is_some() {
                                return Err("親が計画中です".into());
                            }
                            let specs = plan.batch(&self.session, &self.desk)?;
                            if specs.is_empty() {
                                self.auto = Some(AutoStep::Confirm(
                                    plan.preview_run(&self.session, &self.desk)?,
                                ));
                            } else {
                                self.review_job(move || {
                                    ReviewResult::Batch(
                                        specs.into_iter().map(ProposalSpec::prepare).collect(),
                                    )
                                });
                            }
                        }
                        (KeyCode::Char('y'), Some(AutoStep::Proposals(items))) => {
                            plan.batch(&self.session, &self.desk)?;
                            self.review_job(move || {
                                ReviewResult::BatchSaved(
                                    items
                                        .into_iter()
                                        .try_for_each(|p| p.save_approved().map(|_| ())),
                                )
                            });
                        }
                        (KeyCode::Char('y'), Some(AutoStep::Confirm(r))) => {
                            self.auto = Some(AutoStep::Armed(r))
                        }
                        (KeyCode::Char('g'), Some(AutoStep::Armed(r))) => {
                            self.auto = Some(AutoStep::Running(r))
                        }
                        (KeyCode::Char('p'), Some(AutoStep::Running(mut r))) => {
                            r.paused = !r.paused;
                            self.auto = Some(AutoStep::Running(r));
                        }
                        (KeyCode::Char('x'), Some(AutoStep::Running(r))) => {
                            r.cancel(&mut self.desk)?;
                            self.notice = "自律実行を中止 · T で確認".into();
                        }
                        (KeyCode::Char('x'), _) => {}
                        (_, other) => self.auto = other,
                    }
                    self.scroll = 0;
                }
                KeyCode::Char('y' | 'g' | 'b' | 'n' | 'e' | 'o' | 'T') if self.plan_open => {
                    if self.auto.is_some()
                        && (key.code != KeyCode::Char('T')
                            || !matches!(
                                self.auto,
                                Some(AutoStep::Running(_) | AutoStep::Stopped(_))
                            ))
                    {
                        return Ok(false);
                    }
                    let plan = self.plan.as_mut().ok_or("計画なし")?;
                    match key.code {
                        KeyCode::Char('y') if plan.solo() => {
                            self.report = Some(plan.input.clone());
                        }
                        KeyCode::Char('y') if !plan.registered() => {
                            plan.register(&self.session, &mut self.desk)?;
                            if let Some(id) = plan.first_new_agent() {
                                self.selected = id.into();
                                self.notice = "登録済み · 未起動 · o 一括起動".into();
                            } else {
                                self.notice = "登録済み · 未送信".into();
                            }
                            if !plan.has_tasks() {
                                self.plan_open = false;
                                self.plan = None;
                                self.notice = "担当を登録済み · j/k 選択 · o 起動".into();
                            } else {
                                let specs = plan.proposals(&self.desk)?;
                                self.prepare_reviews(specs, false);
                            }
                        }
                        KeyCode::Char('e') if !plan.registered() => {
                            self.report = Some(plan.input.clone());
                            self.revising = true;
                        }
                        KeyCode::Char('o') if plan.registered() => {
                            self.notice = plan.start_owners(&self.session, &mut self.desk)?
                        }
                        KeyCode::Char('T') if plan.registered() => {
                            let tasks = self.desk.tasks.board();
                            self.board = Some(
                                tasks
                                    .iter()
                                    .position(|t| Some(t.id.as_str()) == plan.first_task())
                                    .unwrap_or(0),
                            );
                            self.plan_open = false;
                        }
                        KeyCode::Char('g') if plan.registered() => {
                            self.notice = plan.launch(&self.session, &mut self.desk)?
                        }
                        KeyCode::Char('b') if plan.registered() => {
                            self.report = Some(plan.report(&self.desk, &self.session)?)
                        }
                        KeyCode::Char('n') if !plan.registered() => {
                            self.plan = None;
                            self.plan_open = false;
                            self.notice = "計画を破棄しました".into();
                        }
                        _ => {}
                    }
                    self.scroll = 0;
                }
                KeyCode::Esc
                    if self.detail.is_some()
                        && (self.proposal.is_some() || self.approval.is_some()) =>
                {
                    self.proposal = None;
                    self.approval = None;
                    self.page = Some(String::new());
                    self.scroll = 0;
                }
                KeyCode::Esc => {
                    self.detail = None;
                    self.plan_open = false;
                    self.page = None;
                    self.log = false;
                    self.scroll = 0;
                    self.approval = None;
                }
                KeyCode::Char('y') if self.proposal.is_some() => {
                    let p = self.proposal.take().unwrap();
                    self.page = Some(String::new());
                    self.scroll = 0;
                    self.review_job(move || ReviewResult::Saved(p.save_approved()));
                }
                KeyCode::Char('y') if self.approval.is_some() => {
                    self.desk.tasks.approve(self.approval.take().unwrap());
                    self.page = self.detail.as_ref().map(|_| String::new());
                    self.scroll = 0;
                    self.notice = "承認済み・未送信".into();
                }
                KeyCode::Char('a' | 'o' | 'e' | 'g' | 'x' | 'd' | 'r' | 'b')
                    if self.detail.is_some()
                        && self.proposal.is_none()
                        && self.approval.is_none() =>
                {
                    let id = self.detail.clone().unwrap();
                    self.task_action(key.code, &id)?;
                }
                KeyCode::Char('j') | KeyCode::Down => self.scroll += 1,
                KeyCode::Char('k') | KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
                KeyCode::PageDown => self.scroll += 8,
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(8),
                _ => {}
            }
            return Ok(false);
        }
        match key.code {
            KeyCode::Esc => return Ok(true),
            KeyCode::Char('j' | 'k') | KeyCode::Down | KeyCode::Up => {
                let index = self
                    .desk
                    .manager
                    .agents
                    .keys()
                    .position(|k| *k == self.selected)
                    .unwrap_or(0);
                let next = if matches!(key.code, KeyCode::Down | KeyCode::Char('j')) {
                    index + 1
                } else {
                    index.saturating_sub(1)
                };
                if let Some(id) = self.desk.manager.agents.keys().nth(next) {
                    self.selected = id.clone();
                    self.scroll = 0;
                }
            }
            KeyCode::Char('?') => {
                self.before_help = Some(std::mem::take(&mut self.scroll));
            }
            KeyCode::Char('m') => {
                if self.auto.is_some()
                    || self.planning.is_some()
                    || self.plan.as_ref().is_some_and(|p| !p.registered())
                {
                    return Err("計画の確認後に切り替えてください".into());
                }
                self.mode = self.mode.next();
                self.plan = None;
                self.notice = match self.mode {
                    Mode::Solo => "Solo · 通常チャットのみ",
                    Mode::Team => "Team · Esc → i で親に依頼。担当 ID・役割・工程を共有",
                    Mode::Auto => "Auto · 必要時のみ計画。担当 ID・役割・工程を共有",
                }
                .into();
            }
            KeyCode::Char('b') if self.summary.is_some() && self.auto.is_none() => {
                if self.plan.as_ref().is_some_and(|p| !p.registered()) {
                    return Err("P で計画を確認してください".into());
                }
                self.report = self.summary.clone();
            }
            KeyCode::Char('P') => {
                if self.planning.is_some() {
                    return Err("親が計画中です".into());
                }
                if self.plan.is_none() {
                    return Err("m で Team に切替 → Esc → i で親に依頼".into());
                }
                self.plan_open = true;
                self.scroll = 0;
            }
            KeyCode::Char('T') => {
                self.board = Some(0);
                self.scroll = 0;
            }
            KeyCode::Char('+' | 'L' | 'W' | 't' | ':') => {
                if let KeyCode::Char(c) = key.code {
                    self.begin(c, "")
                }
            }
            KeyCode::Char('w') => {
                let cwd = self.cwd()?;
                self.job(move || worktrees::inspect(&cwd))?;
            }
            KeyCode::Char('S') => {
                self.page = Some(
                    self.desk
                        .manager
                        .agents
                        .values()
                        .map(|a| {
                            format!(
                                "{} · {} · {}\n{}",
                                a.config.id,
                                a.config.provider.label(),
                                a.session,
                                a.config.cwd.display()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                self.scroll = 0;
            }
            KeyCode::Char('!') => {
                if let Some((id, _)) = self
                    .desk
                    .manager
                    .agents
                    .iter()
                    .find(|(_, a)| a.pending.is_some())
                {
                    self.selected = id.clone();
                    self.begin('p', "");
                }
            }
            KeyCode::PageUp => self.scroll += 5,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(5),
            _ => {
                let a = self
                    .desk
                    .manager
                    .agents
                    .get_mut(&self.selected)
                    .ok_or("+ で作成してください")?;
                match key.code {
                    KeyCode::Char('o') => a.start()?,
                    KeyCode::Char('s') => a.stop(false),
                    KeyCode::Char('R') => a.stop(true),
                    KeyCode::Char('x') => a.cancel()?,
                    KeyCode::Char('p') if a.pending.is_some() => self.begin('p', ""),
                    KeyCode::Char('i') => self.begin('i', ""),
                    KeyCode::Char('D') => self.begin('D', ""),
                    KeyCode::Char('e') => {
                        let v = a.config.value().to_string();
                        self.begin('e', &v)
                    }
                    KeyCode::Char('a') => {
                        self.log = true;
                        self.scroll = 0;
                    }
                    KeyCode::Char('d') => {
                        self.page = Some(a.diff.clone());
                        self.scroll = 0;
                    }
                    KeyCode::Enter => {
                        a.unread = false;
                        self.scroll = 0;
                    }
                    _ => {}
                }
            }
        }
        Ok(false)
    }
    pub fn render(&mut self, frame: &mut ratatui::Frame, rect: Rect, focus: Style) {
        let hint = if self.plan_open {
            "チーム計画 · Esc 戻る"
        } else if self.before_help.is_some() {
            "使い方 · Esc 戻る · j/k 移動"
        } else if self.board.is_some() && self.page.is_none() {
            "TASKS · j/k 選択 · Esc 戻る"
        } else if self.locked || self.edit.is_some() || self.create.is_some() {
            "Esc 戻る"
        } else if self.page.is_some() || self.log {
            "Esc 戻る · j/k 移動"
        } else {
            "? 使い方"
        };
        let block = workspace_panel(format!(
            " AGENTS · {:?} · {hint} · 権限 {} · 上限 {} ",
            self.mode,
            self.waiting(),
            self.desk.manager.limit
        ));
        let inner = block.inner(rect);
        self.width = inner.width;
        let w = usize::from(inner.width).max(1);
        let h = usize::from(inner.height);
        let mut rows = vec![];
        if self.page.is_some() || self.log || self.before_help.is_some() || self.plan_open {
            if self.plan_open
                && let Some(plan) = &self.plan
            {
                let label = if let Some(step) = &self.auto {
                    match step {
                        AutoStep::Proposals(_) => "一括提案確認 · y 全提案を承認 · Esc 保留",
                        AutoStep::Confirm(_) => "自律実行確認 · y 全件承認のみ · Esc 保留",
                        AutoStep::Armed(_) => "自律実行を承認済み · g 開始 · Esc 解除",
                        AutoStep::Running(r) if r.paused => "一時停止 · p 再開 · x 中止 · T 詳細",
                        AutoStep::Running(_) if self.waiting() > 0 => "権限待ち · Esc → ! → p 確認",
                        AutoStep::Running(_) => "自律実行中 · p 一時停止 · x 中止 · T 詳細",
                        AutoStep::Stopped(_) => "自律実行停止 · T 詳細 · x 解除",
                    }
                } else if plan.solo() {
                    "y Solo 下書き · n 破棄"
                } else if !plan.registered() {
                    if plan.first_new_agent().is_some() {
                        "y 新規担当を含め一括登録 · n 破棄"
                    } else {
                        "y 登録のみ · n 破棄"
                    }
                } else if plan.mode == Mode::Auto {
                    "登録済み · g 読取専用を予約 · b 報告案"
                } else {
                    "登録済み · g 非実装を実行 · b 報告案"
                };
                super::section_heading(&mut rows, w, Color::Cyan, label);
                if !self.notice.is_empty() {
                    rows.extend(
                        panel_lines(&self.notice, w)
                            .map(|l| l.style(Style::default().fg(Color::Yellow))),
                    );
                }
                if let Some(step) = &self.auto {
                    let text = match step {
                        AutoStep::Proposals(ps) => ps
                            .iter()
                            .map(Proposal::display)
                            .collect::<Vec<_>>()
                            .join("\n\n"),
                        AutoStep::Confirm(r) => format!(
                            "依存順に各1回送信。成功報告で自動完了、実装は別担当の検証成功後に完了。失敗時は後続停止。\n{}",
                            r.display()
                        ),
                        AutoStep::Stopped(e) => e.clone(),
                        _ => String::new(),
                    };
                    for line in text.lines() {
                        rows.extend(panel_lines(&terminal_text(line), w));
                    }
                } else {
                    rows.extend(panel_lines(
                        if plan.registered() && plan.mode == Mode::Auto {
                            "o 一括起動 · a 自律実行（fx） · T 詳細"
                        } else if plan.registered() {
                            "o 一括起動 · T タスク選択"
                        } else {
                            "e 依頼を修正（下書きに戻す）"
                        },
                        w,
                    ));
                }
                rows.extend(panel_lines(
                    &plan.display(&self.desk, self.auto.is_some()),
                    w,
                ));
            } else if self.before_help.is_some() {
                guide(&mut rows, w, true);
            } else if let Some(text) = &self.page {
                if !self.notice.is_empty() {
                    rows.extend(
                        panel_lines(&self.notice, w)
                            .map(|l| l.style(Style::default().fg(Color::Yellow))),
                    );
                }
                let detail;
                let text = if let Some(id) = &self.detail
                    && self.approval.is_none()
                    && self.proposal.is_none()
                {
                    let tasks = &self.desk.tasks;
                    rows.extend(
                        panel_lines(&tasks.next_step(id, &self.desk.manager), w)
                            .map(|l| l.style(Style::default().fg(Color::Cyan))),
                    );
                    detail = tasks.detail(id).unwrap_or_else(|e| e);
                    &detail
                } else {
                    text
                };
                for line in text.split('\n') {
                    rows.extend(panel_lines(&terminal_text(line), w));
                }
            } else if let Some(a) = self.desk.manager.agents.get(&self.selected) {
                rows.extend(panel_lines(
                    &format!("{} · ログ · Esc 戻る", a.config.id),
                    w,
                ));
                super::activity_lines(&mut rows, w, &a.chat);
            }
            self.scroll = self.scroll.min(rows.len().saturating_sub(h));
            rows.drain(..self.scroll);
        } else if let Some(index) = self.board {
            let tasks = self.desk.tasks.board();
            super::section_heading(
                &mut rows,
                w,
                Color::Cyan,
                &format!("{} 件 · Enter 詳細 · v 全履歴", tasks.len()),
            );
            if !self.notice.is_empty() {
                rows.extend(panel_lines(&self.notice, w));
            }
            if let Some(t) = tasks.get(index) {
                rows.extend(panel_lines(
                    &format!(
                        "Enter → {}",
                        self.desk.tasks.next_step(&t.id, &self.desk.manager)
                    ),
                    w,
                ));
            }
            if tasks.is_empty() {
                rows.extend(panel_lines("タスクなし · Esc → t で登録", w));
            }
            let visible = (h.saturating_sub(rows.len()) / 2).max(1);
            let first = (index + 1).saturating_sub(visible);
            for (i, t) in tasks.iter().enumerate().skip(first).take(visible) {
                let color = match t.status {
                    Status::Running => Color::Cyan,
                    Status::Review | Status::Blocked => Color::Yellow,
                    Status::Failed => Color::Red,
                    Status::Ready | Status::Done => Color::Green,
                    _ => Color::DarkGray,
                };
                let owner = if t.agent.is_empty() {
                    "未割当"
                } else {
                    &t.agent
                };
                let state = format!("{:?}", t.status);
                rows.push(super::picker_row(
                    Line::from(vec![
                        super::Span::raw(format!("{} · ", t.id)),
                        super::Span::styled(state, Style::default().fg(color)),
                        super::Span::raw(format!("  {} · {}", owner, t.stage.label())),
                    ]),
                    i == index,
                    focus,
                ));
                let prefix = if t.status == Status::Blocked {
                    format!("依存 {} · ", t.depends.join(","))
                } else {
                    String::new()
                };
                rows.push(Line::raw(format!(
                    "    {}{}",
                    terminal_text(&prefix),
                    terminal_text(&t.title)
                )));
            }
        } else if let Some((cwd, b, p)) = &self.create {
            rows.extend(panel_lines(
                &format!(
                    "{} の HEAD から {b} → {} を作成？ y のみ実行",
                    cwd.display(),
                    p.display()
                ),
                w,
            ));
        } else {
            if self.desk.manager.agents.is_empty() && self.edit.is_none() && !self.locked {
                guide(&mut rows, w, false);
            }
            let mut tail = vec![];
            if let Some(mode) = self.edit {
                let label = match mode {
                    '+' => r#"追加 JSON: {"id":"dev","provider":"fx"}"#,
                    't' => "タスク JSON · 同じ ID で編集",
                    ':' => "操作: show / focus / edit / run / done / retry / cancel + ID",
                    'e' => "設定 JSON · Ctrl+U 消去",
                    'p' => "権限: 番号 + Enter / Esc 保留",
                    'i' => "送信 Enter · Esc 取消",
                    'W' => "ブランチ名 作成先（隣接）",
                    'L' => "並列数 1〜16",
                    'D' => "履歴ごと削除: ID を入力",
                    _ => "",
                };
                tail.extend(panel_lines(label, w));
                if self.input.text.is_empty() {
                    let example = match mode {
                        '+' => "Enter 登録 → o 起動 · cwd 省略時は起動場所",
                        't' => TASK_EXAMPLE,
                        ':' => "例: run check → Enter （先頭の : は不要）",
                        _ => "",
                    };
                    if !example.is_empty() {
                        tail.extend(
                            panel_lines(example, w)
                                .map(|l| l.style(Style::default().fg(Color::Cyan))),
                        );
                    }
                }
                let mut text = self.input.text.clone();
                text.insert(self.input.cursor, '▏');
                tail.extend(panel_lines(&format!("❯ {text}"), w));
            } else if !self.locked {
                let shortcuts = [
                    (Color::Cyan, "担当", "+ 追加   j/k 選択   o 起動   i 送信"),
                    (Color::Yellow, "操作", "x 中止   s 停止   R 再起動   ! 権限"),
                    (
                        Color::Magenta,
                        "計画",
                        "m モード   P 計画   t 登録   T 一覧",
                    ),
                    (Color::Green, "確認", ": 操作   a ログ   d 差分   ? 使い方"),
                ];
                for (color, label, keys) in shortcuts {
                    let line = Line::from(vec![
                        super::Span::styled(format!("{label}  "), Style::default().fg(color)),
                        super::Span::raw(keys),
                    ]);
                    if line.width() <= w {
                        tail.push(line);
                    } else {
                        tail.extend(panel_lines(&keys.replace("   ", " "), w));
                    }
                }
            }
            if !self.notice.is_empty() {
                tail.extend(
                    panel_lines(&self.notice, w)
                        .map(|l| l.style(Style::default().fg(Color::Yellow))),
                );
            }
            let space = h.saturating_sub(tail.len());
            let index = self
                .desk
                .manager
                .agents
                .keys()
                .position(|id| *id == self.selected)
                .unwrap_or(0);
            let count = if self.edit == Some('p') {
                1
            } else {
                (space / 3).max(1)
            };
            for (id, a) in self
                .desk
                .manager
                .agents
                .iter()
                .skip((index + 1).saturating_sub(count))
                .take(count)
            {
                let mark = if a.pending.is_some() {
                    "!"
                } else if a.unread {
                    "●"
                } else {
                    "○"
                };
                let color = match a.state {
                    State::Running | State::Starting => Color::Cyan,
                    State::WaitingForPermission | State::WaitingForReview => Color::Yellow,
                    State::Failed => Color::Red,
                    State::Idle => Color::Green,
                    _ => Color::DarkGray,
                };
                let row = Line::from(vec![
                    super::Span::styled(format!("{mark} "), Style::default().fg(color)),
                    super::Span::raw(format!("{} · ", terminal_text(&a.config.name))),
                    super::Span::styled(format!("{:?}", a.state), Style::default().fg(color)),
                    super::Span::styled(
                        format!("  {}", a.config.provider.label()),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]);
                rows.push(super::picker_row(row, self.selected == *id, focus));
            }
            if let Some(a) = self.desk.manager.agents.get_mut(&self.selected) {
                let cfg = &a.config;
                if let Some(title) = self.desk.tasks.current(&cfg.id) {
                    rows.push(Line::from(format!("Task: {}", terminal_text(title))));
                }
                let elapsed = a
                    .started
                    .filter(|_| a.chat.active)
                    .map(|t| format!(" · {}s", t.elapsed().as_secs()))
                    .unwrap_or_default();
                let header = format!(
                    "{} · {} {}{}\n{} · {}\n{}",
                    cfg.id,
                    cfg.provider.label(),
                    if a.model.is_empty() {
                        &cfg.model
                    } else {
                        &a.model
                    },
                    elapsed,
                    terminal_text(&cfg.cwd.to_string_lossy()),
                    terminal_text(&cfg.role),
                    if self.edit == Some('p') { "" } else { &a.last }
                );
                if !a.branch.is_empty() {
                    rows.push(Line::styled(
                        format!("  ⎇ {}", a.branch),
                        Style::default().fg(Color::Green),
                    ));
                }
                if self.edit != Some('p') {
                    if space > rows.len() + 6 {
                        rows.push(Line::styled(
                            "─".repeat(w),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                    rows.extend(panel_lines(&header, w));
                }
                let room = space.saturating_sub(rows.len());
                let mut body = vec![];
                if self.edit == Some('p') {
                    if let Some(p) = &a.pending {
                        body.extend(panel_lines(
                            &format!(
                                "{} · {}\n{}",
                                cfg.id,
                                terminal_text(&cfg.cwd.to_string_lossy()),
                                p.display()
                            ),
                            w,
                        ));
                    }
                } else {
                    a.unread = false;
                    body = history_rows(&a.chat.messages, w, room.saturating_add(self.scroll));
                }
                let max = body.len().saturating_sub(room);
                self.scroll = self.scroll.min(max);
                let start = if self.edit == Some('p') {
                    self.scroll
                } else {
                    max - self.scroll
                };
                rows.extend(body.into_iter().skip(start).take(room));
            }
            rows.truncate(space);
            rows.extend(tail);
            if rows.len() > h {
                rows.drain(..rows.len() - h);
            }
        }
        frame.render_widget(Paragraph::new(rows).block(block), rect);
    }
}

const TASK_EXAMPLE: &str =
    r#"{"id":"check","title":"調査","text":"構成を説明して","agent":"dev","cwd":"."}"#;

fn guide(rows: &mut Vec<Line<'static>>, width: usize, full: bool) {
    super::section_heading(rows, width, Color::Cyan, "最初のエージェント");
    rows.extend(panel_lines(
        "自動提案: m → Esc → i で依頼 → Esc → P で確認 → y 登録\n手動で追加する場合:",
        width,
    ));
    rows.extend(panel_lines(
        r#"1. + を押し、次の JSON を入力して Enter
{"id":"dev","provider":"fx"}
2. o で起動し、Idle になるまで待つ
3. i で依頼を入力し、Enter で送信"#,
        width,
    ));
    if !full {
        rows.extend(panel_lines("\n? でタスクの例や権限確認の手順を表示", width));
        return;
    }
    rows.extend(panel_lines(
        "接続先: fx / Pi / Sakana / Codex
cwd は作業場所。省略時は起動場所です。
入力中は Ctrl+U で消去、Esc で取消。",
        width,
    ));
    super::section_heading(rows, width, Color::Magenta, "親チャットから依頼");
    rows.extend(panel_lines(
        "m で Solo → Team → Auto を切替。Solo は通常通り。
Team は分担案、Auto は必要なときだけ提案。
担当 ID・役割・工程・状態を親に共有します。
Esc → i で依頼 → 応答後 Esc → P
不足する担当も提案します。y 一括登録 · e 修正 · n 破棄
Auto の単独提案は y で Solo 下書きへ（未送信）。
登録後 o 担当を一括起動 · T 一覧 · g 非実装を実行
Auto の通常 g は Pi / Sakana のみ一度実行予約。
fx 自律実行: o → a → 提案と送信内容を各 y → g。
p 次の送信を一時停止・再開 · x 中止 · T 詳細。
実装は登録時に未承認の提案を作成します。
b で完了結果を親の下書きへ。確認後 Enter。
:collect ID で以前の計画も同じ親に集約。",
        width,
    ));
    super::section_heading(rows, width, Color::Yellow, "切替・権限・復旧");
    rows.extend(panel_lines(
        "j/k で担当を選択。切替後も作業は継続。
● 未読 · PgUp/PgDn 会話移動 · Enter 最新へ
! 権限待ちへ移動 · p 選択中の要求を確認
操作と場所を確認し、番号 → Enter。Esc は保留。
x 実行を中止 · s 停止 · R 再起動（再送なし）
e 停止中に設定編集 · D ID 確認後に履歴ごと削除
L 並列上限 1〜16 · S セッション一覧 · a ログ",
        width,
    ));
    super::section_heading(rows, width, Color::Green, "タスクの登録から完了まで");
    rows.extend(panel_lines(
        "t で次の JSON を入力し Enter。登録だけでは実行しません。",
        width,
    ));
    rows.extend(panel_lines(TASK_EXAMPLE, width));
    rows.extend(panel_lines(
        "T 一覧 → Enter 詳細 / v 全履歴 · Esc 戻る
詳細: o 起動 · e 編集 · g 実行 · x 中止
実装: a → 提案を確認し y → 実装確認で y → g 送信
Review: d 完了 / r 再修正 · b 親への報告案
失敗・中止: r で再試行の準備。自動送信しません。
: を押してコマンドを入力 → Enter
:run check    Ready の作業を開始
:show check   応答・差分・確認結果を表示
Review になったら次のどちらかを選択
:done check 確認済み    完了
:revise check 指摘内容  修正待ちに戻す",
        width,
    ));
    super::section_heading(rows, width, Color::Cyan, "タスク操作 · ID はタスク ID");
    rows.extend(panel_lines(
        ":focus ID  担当へ移動 · :edit ID  内容を編集
:assign ID dev  担当を dev に変更
:suggest ID  候補を表示
:auto ID dev,sub  候補内で割当のみ
:queue ID  Pi / Sakana の非実装作業を一度だけ実行予約
:unqueue ID  予約解除 · :cancel ID  中止
:retry ID  再試行可能に戻す（再送は :run ID）
:delete ID  履歴・依存元のない作業を削除
:delegate 親ID  子タスクの下書き
:report 親ID  親への報告下書き（内容を確認して送信）",
        width,
    ));
    super::section_heading(rows, width, Color::Magenta, "作業場所・実装レビュー");
    rows.extend(panel_lines(
        "w worktree と変更を確認 · d 直近ターンの差分
W ブランチ名 新規ディレクトリ名 → Enter → y で作成
並列で書き込む場合は担当ごとに別の cwd を指定。
実装は fx のみ。T → Enter → a で提案作成・確認。既存の承認済み提案は review に ID を指定可能。
:approve ID → 内容確認 → y で承認（未送信）
:run ID で開始。提案変更後は再承認が必要です。",
        width,
    ));
}

// 末尾基準のスクロールなので、表示範囲より古い発言は折り返さない。
fn history_rows(messages: &[crate::Message], width: usize, needed: usize) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    for m in messages.iter().rev() {
        if rows.len() >= needed {
            break;
        }
        let who = if m.role == Role::User { "❯" } else { "▋" };
        rows.extend(panel_lines(&format!("{who} {}", m.text), width).rev());
    }
    rows.reverse();
    rows
}

#[test]
fn history_keeps_wrapped_tail_in_order() {
    let messages = (0..10000)
        .map(|id| crate::Message {
            id,
            role: Role::User,
            text: format!("{id}\nend\n"),
            attachments: vec![],
        })
        .collect::<Vec<_>>();
    let rows = history_rows(&messages, 20, 3);
    assert_eq!(
        rows,
        vec![
            Line::raw("❯ 9998"),
            Line::raw("end"),
            Line::raw("❯ 9999"),
            Line::raw("end")
        ]
    );
}

#[test]
fn help_scroll_is_separate_from_chat_and_text_entry() {
    let mut pane = Pane {
        scroll: 7,
        ..Pane::default()
    };
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    assert!(!pane.key(key('?')));
    assert!(!pane.key(key('j')));
    assert_eq!(pane.scroll, 1);
    assert!(!pane.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert_eq!(pane.scroll, 7);
    pane.begin('i', "");
    assert!(!pane.key(key('?')));
    assert_eq!(pane.input.text, "?");
    assert!(pane.before_help.is_none());
}
