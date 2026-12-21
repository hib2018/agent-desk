use super::*;
use crate::{
    ael, agents,
    prop_review::{self, Answer, Review},
    workspace, worktrees,
};
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct Tools {
    pub page: Page,
    pub busy: bool,
    pub open: bool,
    form: Option<Entity<Input>>,
    error: String,
    revision: usize,
}
#[derive(Default)]
pub(super) enum Page {
    #[default]
    Empty,
    Text(String),
    Note(String),
    Skills(Vec<workspace::SkillCandidate>),
    Reviews(Vec<(String, String)>),
    Review(Review),
    SaveError(Review, String),
    Form,
    Confirm(String, PathBuf),
}
pub(super) enum Job {
    Form,
    Git,
    Note,
    Skills,
    Ael,
    Reviews,
    Open(String),
    Prepare(String),
    Create(String, PathBuf),
    Save(Review),
}

fn destination(root: &std::path::Path, name: &str) -> Result<PathBuf, String> {
    if name.is_empty()
        || name.starts_with(['.', '-'])
        || name.len() > 120
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || "._-".contains(c))
    {
        return Err("英数字と . _ - で名前を指定してください（先頭の . - は不可）".into());
    }
    Ok(root
        .parent()
        .ok_or("親ディレクトリがありません")?
        .join(name))
}
fn resolved(review: &Review) -> bool {
    !review.saved
        && !review.items.is_empty()
        && review
            .items
            .iter()
            .all(|item| !matches!(item.answer, Answer::Pending))
}
impl Job {
    fn run(self) -> Result<Page, String> {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        match self {
            Self::Form => Ok(Page::Form),
            Self::Git => {
                let status = worktrees::changes(&worktrees::root(&cwd)?)
                    .map(|s| {
                        s.lines()
                            .take(200)
                            .map(crate::backend::terminal_text)
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_else(|e| e);
                Ok(Page::Text(format!(
                    "Git status · 最大200行\n{status}\n\n{}",
                    worktrees::inspect(&cwd)?
                )))
            }
            Self::Note => workspace::read_note()
                .map(Page::Note)
                .map_err(|e| e.to_string()),
            Self::Skills => workspace::skill_candidates()
                .map(Page::Skills)
                .map_err(|e| e.to_string()),
            Self::Ael => match ael::Review::load().map_err(|e| e.to_string())? {
                ael::Review::Unsupported(reason) => Ok(Page::Text(reason)),
                ael::Review::Report(report) => {
                    let mut text = format!(
                        "AEL · {}\n{}\n{}",
                        report.root.display(),
                        report.base,
                        report.check
                    );
                    for row in report.rows {
                        text.push_str(&format!("\n\n{}\n{}", row.title, row.detail));
                        if let Some(location) = row.location {
                            text.push_str(&format!("\n{}", location.label()));
                        }
                    }
                    Ok(Page::Text(text))
                }
            },
            Self::Prepare(name) => {
                let path = destination(&worktrees::root(&cwd)?, &name)?;
                Ok(Page::Confirm(name, path))
            }
            Self::Create(branch, path) => {
                let _lease = agents::lease(&cwd, Provider::Fx).map_err(|e| e.to_string())?;
                if destination(&worktrees::root(&cwd)?, &branch)? != path {
                    return Err("作成先が変わりました".into());
                }
                worktrees::create(&cwd, &branch, &path).map(Page::Text)
            }
            Self::Reviews => prop_review::list(&cwd)
                .map(Page::Reviews)
                .map_err(|e| e.to_string()),
            Self::Open(name) => Review::pending(&cwd, &name)
                .map(Page::Review)
                .map_err(|e| e.to_string()),
            Self::Save(mut r) => {
                if !resolved(&r) {
                    return Err("未判定の項目があります".into());
                }
                let result = agents::lease(&cwd, Provider::Fx).and_then(|_lease| r.save(&cwd));
                match result {
                    Ok(()) => Ok(Page::Text(format!(
                        "{} · 判定を保存しました（未送信）",
                        r.name
                    ))),
                    Err(e) => Ok(Page::SaveError(r, e.to_string())),
                }
            }
        }
    }
}
impl Preview {
    pub(super) fn tool(&mut self, job: Job, cx: &mut Context<Self>) {
        if self.live.is_none() || self.tools.busy {
            return;
        }
        if let Some(t) = &mut self.team {
            t.open = false;
        }
        self.tools.open = true;
        if matches!(&self.tools.page,Page::Review(r) if r.items.iter().any(|i| !matches!(i.answer,Answer::Pending)))
        {
            self.tools.error = "未保存の判定があります。保存または破棄してください".into();
            cx.notify();
            return;
        }
        self.tools.busy = true;
        self.tools.error.clear();
        self.tools.revision += 1;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { job.run() })
                .await;
            let _ = this.update(cx, |this, cx| {
                let tools = &mut this.tools;
                tools.busy = false;

                match result {
                    Ok(Page::SaveError(r, e)) => {
                        tools.error = e;
                        tools.page = Page::Review(r);
                    }
                    Ok(page) => {
                        if matches!(page, Page::Form | Page::Review(_)) {
                            tools.form = Some(cx.new(Input::new));
                        }
                        tools.page = page;
                    }
                    Err(e) => tools.error = e,
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn save_review(&mut self, cx: &mut Context<Self>) {
        if self.tools.busy || !matches!(&self.tools.page,Page::Review(r) if resolved(r)) {
            return;
        }
        if let Page::Review(r) = std::mem::take(&mut self.tools.page) {
            self.tool(Job::Save(r), cx);
        }
    }
    pub(super) fn tool_page(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let accent = rgb(if self.dark { 0x91c9f7 } else { 0x155e98 });
        let revision = self.tools.revision;
        let action = |key: &'static str, i: usize, label: String| {
            div()
                .id((key, i))
                .flex_none()
                .text_color(accent)
                .cursor_pointer()
                .py_1()
                .hover(|d| d.underline())
                .child(label)
        };
        let mut body = div()
            .id(("tools", revision))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .text_sm()
            .child(
                action("close", 0, "← チャット".into()).on_click(cx.listener(
                    |this, _, window, cx| {
                        this.tools.open = false;
                        window.focus(&this.sessions[0].input.read(cx).focus_handle(cx), cx);
                        cx.notify();
                    },
                )),
            )
            .when(!self.tools.error.is_empty(), |d| {
                d.child(div().flex_none().child(self.tools.error.clone()))
            });
        if self.tools.busy {
            return body.child("処理中…").into_any_element();
        }
        let form = self.tools.form.clone();
        match &self.tools.page {
            Page::Empty | Page::SaveError(..) => {}
            Page::Form => {
                body = body
                    .child("新しいブランチ名（兄弟ディレクトリも同名）")
                    .child(form.unwrap())
                    .child(
                        action("prepare", 0, "作成先を確認".into()).on_click(cx.listener(
                            |this, _, _, cx| {
                                if let Some(name) = this
                                    .tools
                                    .form
                                    .as_ref()
                                    .and_then(|f| f.read(cx).draft())
                                    .map(str::to_owned)
                                {
                                    this.tool(Job::Prepare(name), cx);
                                }
                            },
                        )),
                    )
            }
            Page::Note(note) => {
                body = body.child(workspace::NOTE_PATH).child(markdown::render(
                    if note.is_empty() {
                        "メモはありません"
                    } else {
                        note
                    },
                    self.dark,
                ))
            }
            Page::Skills(skills) => {
                body = body.child(format!(
                    "Skills · {} 件 · 選択で下書きの先頭に追加",
                    skills.len()
                ));
                for (i, skill) in skills.iter().enumerate() {
                    let name = skill.name.clone();
                    let title = format!("${name} · {}", skill.source);
                    if skill.ambiguous {
                        body = body.child(format!("{title} · 同名のため追加不可"));
                    } else {
                        body = body.child(action("skill", i, title).on_click(cx.listener(
                            move |this, _, window, cx| {
                                if this.tools.busy || this.tools.revision != revision {
                                    return;
                                }
                                let input = &this.sessions[0].input;
                                if input.update(cx, |i, cx| i.prepend_skill(&name, cx)) {
                                    this.tools.open = false;
                                    window.focus(&input.read(cx).focus_handle(cx), cx);
                                } else {
                                    this.tools.error = "変換中の文字を確定してください".into();
                                }
                                cx.notify();
                            },
                        )));
                    }
                    body = body.child(div().flex_none().child(skill.description.clone()));
                }
            }
            Page::Text(text) => {
                body = body.child(div().flex_none().font_family("Menlo").child(text.clone()))
            }
            Page::Confirm(branch, path) => {
                let branch = branch.clone();
                let path = path.clone();
                body = body
                    .child(format!(
                        "HEAD から新規ブランチと worktree を作成します。\n{branch}\n{}",
                        path.display()
                    ))
                    .child(
                        action("create", 0, "確認して作成".into()).on_click(cx.listener(
                            move |this, _, _, cx| {
                                if this.tools.revision == revision {
                                    this.tool(Job::Create(branch.clone(), path.clone()), cx);
                                }
                            },
                        )),
                    );
            }
            Page::Reviews(rows) => {
                body =
                    body.child(format!("未判定の提案 · {} 件", rows.len()))
                        .children(rows.iter().enumerate().map(|(i, (name, title))| {
                            let name = name.clone();
                            action("review", i, format!("{title} · {name}")).on_click(cx.listener(
                                move |this, _, _, cx| this.tool(Job::Open(name.clone()), cx),
                            ))
                        }))
            }
            Page::Review(r) => {
                body = body.child(format!("{} · {}", r.title, r.name)).child(
                    action("discard-review", 0, "判定を破棄して一覧へ".into()).on_click(
                        cx.listener(move |this, _, _, cx| {
                            if this.tools.revision == revision && !this.tools.busy {
                                this.tools.page = Page::Empty;
                                this.tool(Job::Reviews, cx);
                            }
                        }),
                    ),
                );
                for (i, item) in r.items.iter().enumerate() {
                    let status = match &item.answer {
                        Answer::Pending => "未判定".into(),
                        Answer::Approved => "承認".into(),
                        Answer::Rejected => "却下".into(),
                        Answer::ChangeRequested(s) => format!("修正: {s}"),
                    };
                    body = body
                        .child(div().flex_none().child(format!(
                            "{}. {}\n判定: {status}",
                            i + 1,
                            item.topic
                        )))
                        .child(
                            div().flex().flex_none().gap_3().children(
                                ["承認", "却下", "コメントで修正依頼", "保留"]
                                    .into_iter()
                                    .enumerate()
                                    .map(|(k, label)| {
                                        action("decision", 4 * i + k, label.into()).on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                let tools = &mut this.tools;
                                                if tools.revision != revision || tools.busy {
                                                    return;
                                                }
                                                if let Page::Review(r) = &mut tools.page {
                                                    tools.error.clear();
                                                    cx.notify();
                                                    r.items[i].answer = match k {
                                                        0 => Answer::Approved,
                                                        1 => Answer::Rejected,
                                                        2 => {
                                                            let Some(comment) = tools
                                                                .form
                                                                .as_ref()
                                                                .and_then(|f| f.read(cx).draft())
                                                            else {
                                                                tools.error =
                                                                "下のコメント欄に入力してください"
                                                                    .into();
                                                                return;
                                                            };
                                                            Answer::ChangeRequested(
                                                                comment.to_string(),
                                                            )
                                                        }
                                                        _ => Answer::Pending,
                                                    };
                                                }
                                            }),
                                        )
                                    }),
                            ),
                        );
                }
                body = body
                    .child("修正コメント（入力後に対象項目の修正依頼を選択）")
                    .child(form.unwrap())
                    .when(resolved(r), |d| {
                        d.child(
                            action("save", 0, "全判定を保存（送信なし）".into()).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    if this.tools.revision == revision {
                                        this.save_review(cx);
                                    }
                                }),
                            ),
                        )
                    });
            }
        }
        body.into_any_element()
    }
}

#[test]
fn worktree_preview_cannot_escape_sibling() {
    let root = std::path::Path::new("/tmp/project");
    assert_eq!(
        destination(root, "feat-01").unwrap(),
        PathBuf::from("/tmp/feat-01")
    );
    for bad in ["..", "../x", "-a", "/tmp/a", "a\nb", "a/b", ".hidden", ""] {
        assert!(destination(root, bad).is_err());
    }
}
