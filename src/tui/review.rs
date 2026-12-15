use super::{
    Composer, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, Line, Paragraph, Rect, Style,
    panel_lines, state_dir, terminal_text, workspace_panel, write_private_state,
};
use crate::prop_review::{self, Answer, Review};
use ratatui::Frame;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

#[derive(Default)]
pub(super) struct ReviewPane {
    root: PathBuf,
    names: Vec<String>,
    review: Option<Review>,
    selected: usize,
    proposal_row: usize,
    editor: Option<(bool, Composer)>,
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
    pub(super) fn reload(&mut self) {
        self.names.clear();
        self.selected = 0;
        self.notice = (|| -> io::Result<()> {
            self.root = crate::ael::git_root(&std::env::current_dir()?)?;
            self.names = prop_review::list(&self.root)?;
            Ok(())
        })()
        .err()
        .map(|err| err.to_string());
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
        if let Some((_, input)) = &mut self.editor {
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
        if self.editor.is_some() || self.saving || self.waiting() {
            return;
        }
        let n = self
            .review
            .as_ref()
            .map_or(self.names.len(), |review| review.items.len());
        self.selected = if down {
            self.selected.saturating_add(step).min(n.saturating_sub(1))
        } else {
            self.selected.saturating_sub(step)
        };
        self.discard = false;
        self.notice = None;
    }

    pub(super) fn key(&mut self, key: KeyEvent, width: u16) -> bool {
        if self.waiting() {
            return false;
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
                        review.items[self.selected].answer = Answer::Comment(value);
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
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(true, 1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(false, 1),
            KeyCode::Esc if self.review.is_none() => return true,
            KeyCode::Esc if self.dirty && !self.discard => self.discard = true,
            KeyCode::Esc => {
                self.review = None;
                self.dirty = false;
                self.discard = false;
                self.reload();
                self.selected = self.proposal_row.min(self.names.len().saturating_sub(1));
            }
            KeyCode::Enter if self.review.is_none() && key.kind == KeyEventKind::Press => {
                if let Some(name) = self.names.get(self.selected) {
                    match Review::open(&self.root, name) {
                        Ok(mut review) => {
                            self.notice = link_path(&self.root, name)
                                .and_then(|path| review.load_links(&self.root, &path))
                                .err()
                                .map(|err| format!("関連付けの読み込み: {err}"));
                            self.link_write_blocked = self.notice.is_some();
                            self.review = Some(review);
                            self.proposal_row = self.selected;
                            self.selected = 0;
                        }
                        Err(err) => self.notice = Some(err.to_string()),
                    }
                }
            }
            KeyCode::Char('r') if self.review.is_none() => self.reload(),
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
            KeyCode::Char(action @ ('a' | 'x' | 'c' | 'l' | 's'))
                if key.kind == KeyEventKind::Press =>
            {
                if let Some(review) = &mut self.review
                    && !review.saved
                {
                    self.notice = None;
                    let item = &mut review.items[self.selected];
                    match action {
                        'a' | 'x' => {
                            item.answer = if action == 'a' {
                                Answer::Approved
                            } else {
                                Answer::Pending
                            };
                            self.dirty = true;
                        }
                        'c' | 'l' => {
                            let text = match (action, &item.answer) {
                                ('c', Answer::Comment(text)) => text.clone(),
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

    pub(super) fn render(&self, frame: &mut Frame, area: Rect, focus: Style) {
        let block = workspace_panel("提案レビュー · prop-review");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let (width, height) = (usize::from(inner.width).max(1), usize::from(inner.height));
        let mut lines = Vec::new();
        let mut details = Vec::new();
        let labels: Vec<_> = if let Some(review) = &self.review {
            lines.push(Line::raw(review.name.clone()));
            let help = if self.saving {
                "レビュー結果を保存しますか？ Enter / Esc"
            } else if self.discard {
                "未保存の判定を破棄: Esc をもう一度"
            } else if self.waiting() {
                "AEL の仕様を確認中…"
            } else if review.saved {
                "保存済み · Esc: 一覧"
            } else {
                "a 承認 · c コメント · x 未確認 · l 紐づけ · o 仕様 · s 保存"
            };
            lines.extend(panel_lines(help, width));
            let item = &review.items[self.selected];
            if let Some(key) = review.links.get(&self.selected) {
                details.extend(panel_lines(&format!("AEL: {}", terminal_text(key)), width));
            }
            details.extend(panel_lines(&terminal_text(&item.topic), width));
            if let Answer::Comment(comment) = &item.answer {
                details.extend(panel_lines(&terminal_text(comment), width));
            }
            review
                .items
                .iter()
                .map(|item| {
                    let label = match item.answer {
                        Answer::Approved => "承認",
                        Answer::Comment(_) => "指摘",
                        Answer::Pending => "未確認",
                    };
                    Line::raw(format!("{label}  {}", terminal_text(&item.topic)))
                })
                .collect()
        } else {
            lines.push(Line::raw("j/k 選択 · Enter 開く · r 更新 · Esc 戻る"));
            if self.names.is_empty() {
                lines.push(Line::raw("未レビューの提案はありません"));
            }
            self.names
                .iter()
                .map(|name| Line::raw(name.clone()))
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
        if let Some((link, input)) = &self.editor {
            lines.push(Line::raw(if *link {
                "AEL の仕様 ID（Enter: 確定 / 空欄: 解除）"
            } else {
                "コメント（Enter: 確定 / Esc: 取消）"
            }));
            let text = format!(
                "{}▏{}",
                &input.text[..input.cursor],
                &input.text[input.cursor..]
            );
            lines.extend(panel_lines(&text, width));
        } else {
            let room = height.saturating_sub(lines.len());
            let detail_height = details.len().min(room / 2);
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
            lines.extend(details.into_iter().take(detail_height));
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }
}
