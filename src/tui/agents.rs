use super::{
    Color, Composer, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, Line, Paragraph, Rect, Style,
    panel_lines, workspace_panel,
};
use crate::{
    Role,
    agents::{Config, Desk},
    backend::terminal_text,
    worktrees,
};
use std::{path::PathBuf, sync::mpsc};

#[derive(Default)]
pub(super) struct Pane {
    desk: Desk,
    selected: String,
    edit: Option<char>,
    editing_task: Option<String>,
    input: Composer,
    width: u16,
    notice: String,
    page: Option<String>,
    log: bool,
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
    pub fn active(&self) -> bool {
        self.git.is_some() || self.desk.active()
    }
    pub fn waiting(&self) -> usize {
        self.desk.waiting()
    }
    pub fn poll(&mut self) {
        if let Err(e) = self.desk.poll() {
            self.notice = format!("保存失敗: {e}");
        }
        if let Some(rx) = &self.git
            && let Ok(result) = rx.try_recv()
        {
            self.git = None;
            self.notice.clear();
            self.page = Some(result.unwrap_or_else(|e| e));
            self.scroll = 0;
        }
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
        let text = self.input.text.trim();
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
            ':' if text.starts_with("edit ") => {
                let id = text[5..].to_owned();
                let draft = self.desk.tasks.draft(&id)?;
                self.begin('t', &draft);
                self.editing_task = Some(id);
                return Ok(());
            }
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
                let preview = self.desk.tasks.preview(&text[8..], &self.desk.manager)?;
                self.page = Some(preview.display());
                self.approval = Some(preview);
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
            ':' => self.notice = self.desk.tasks.command(text, &mut self.desk.manager)?,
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
                Some("show" | "focus" | "approve" | "suggest")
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
        if self.page.is_some() || self.log {
            match key.code {
                KeyCode::Esc => {
                    self.page = None;
                    self.log = false;
                    self.scroll = 0;
                    self.approval = None;
                }
                KeyCode::Char('y') if self.approval.is_some() => {
                    self.desk.tasks.approve(self.approval.take().unwrap());
                    self.page = None;
                    self.notice = "承認済み・未送信".into();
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
            KeyCode::Char('T') => {
                self.page = Some(self.desk.tasks.list());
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
        let block = workspace_panel(format!(
            " AGENTS  +   上限 {} · 権限 {} ",
            self.desk.manager.limit,
            self.waiting()
        ));
        let inner = block.inner(rect);
        self.width = inner.width;
        let w = usize::from(inner.width).max(1);
        let h = usize::from(inner.height);
        let mut rows = vec![];
        if self.page.is_some() || self.log {
            if let Some(text) = &self.page {
                rows.extend(panel_lines(text, w));
            } else if let Some(a) = self.desk.manager.agents.get(&self.selected) {
                rows.extend(panel_lines(
                    &format!("{} · ログ · Esc 戻る", a.config.id),
                    w,
                ));
                super::activity_lines(&mut rows, w, &a.chat);
            }
            self.scroll = self.scroll.min(rows.len().saturating_sub(h));
            rows.drain(..self.scroll);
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
                let mut text = self.input.text.clone();
                text.insert(self.input.cursor, '▏');
                tail.extend(panel_lines(&format!("❯ {text}"), w));
            } else {
                tail.extend(panel_lines("j/k 選択 · i 送信 · p 権限 · ! 移動\no 起動 s 停止 R 再起動 x 中止\ne 編集 D 削除 L 上限 S 履歴 a ログ\nw Git W 作成 d 差分 Esc 戻る\nt タスク T 一覧 : 操作",w));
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
                let row = Line::from(format!(
                    "{mark} {} · {:?}",
                    terminal_text(&a.config.name),
                    a.state
                ));
                rows.push(if self.selected == *id {
                    row.style(focus)
                } else {
                    row
                });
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
                    rows.push(Line::from(a.branch.clone()));
                }
                if self.edit != Some('p') {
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
