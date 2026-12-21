mod board;
mod input;
mod live;
mod markdown;
mod team;
mod tools;
use crate::{backend::Provider, chat::ChatRequest, session::SessionSwitch};
use live::Live;

use crate::{Role, chat::Conversation};
use gpui::{
    App, Bounds, Context, CursorStyle, Entity, FocusHandle, Focusable, FollowMode, KeyDownEvent,
    ListAlignment, ListState, MouseButton, MouseMoveEvent, Window, WindowAppearance, WindowBounds,
    WindowOptions, div, list, prelude::*, px, rgb, size,
};
use input::{Input, Submit};
use std::time::Duration;

pub fn run(connected: bool) -> Result<(), Box<dyn std::error::Error>> {
    gpui_platform::application().run(move |cx: &mut App| {
        input::bind(cx);
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1180.), px(760.)),
                cx,
            ))),
            window_min_size: Some(size(px(640.), px(420.))),
            ..Default::default()
        };
        let opening = cx.open_window(options, move |window, cx| {
            window.set_window_title(if connected {
                "agent-desk · fx"
            } else {
                "agent-desk · Local Preview"
            });
            cx.new(|cx| {
                let focus = cx.focus_handle();
                let live = connected.then(|| Live::connect(cx));
                let sessions: Vec<_> = SESSIONS
                    .iter()
                    .take(if connected { 1 } else { SESSIONS.len() })
                    .map(|&(_, question, answer)| Session {
                        input: Preview::composer(cx),
                        transcript: if connected {
                            Transcript::new(Conversation::default())
                        } else {
                            Transcript::sample(question, answer)
                        },
                    })
                    .collect();
                window.focus(&sessions[0].input.read(cx).focus_handle(cx), cx);
                Preview {
                    focus,
                    sessions,
                    live,
                    selected: 0,
                    team: None,
                    agent_form: None,
                    tools: tools::Tools::default(),
                    dark: matches!(
                        window.appearance(),
                        WindowAppearance::Dark | WindowAppearance::VibrantDark
                    ),
                    panels: Panels {
                        widths: [226., 282.],
                        visible: [true, true],
                        preferred: 0,
                    },
                    dragging: None,
                }
            })
        });
        cx.spawn(async move |cx| {
            if let Err(e) = opening.await {
                eprintln!("GUI を開けません: {e}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
    Ok(())
}

struct Panels {
    widths: [f32; 2],
    visible: [bool; 2],
    preferred: usize,
}

impl Panels {
    fn layout(&self, width: f32) -> [f32; 2] {
        // 狭いときは最後に開いた側を優先し、元の幅は保存しておく。
        let mut available = (width - 380.).max(0.);
        let mut result = [0.; 2];
        for i in [self.preferred, 1 - self.preferred] {
            if self.visible[i] && available >= 200. {
                result[i] = self.widths[i].min(available);
                available -= result[i];
            }
        }
        result
    }
    fn toggle(&mut self, i: usize, width: f32) {
        self.visible[i] = self.layout(width)[i] == 0.;
        self.preferred = i;
    }
}

struct Preview {
    focus: FocusHandle,
    sessions: Vec<Session>,
    live: Option<Live>,
    team: Option<team::Team>,
    agent_form: Option<[Entity<Input>; 3]>,
    tools: tools::Tools,
    panels: Panels,
    dragging: Option<usize>,
    selected: usize,
    dark: bool,
}

const SESSIONS: [(&str, &str, &str); 3] = [
    (
        "main",
        "GPUI への移行を進めたい。",
        "**ローカルプレビュー**では、下の入力欄から Markdown の表示を試せます。\n\n- `Enter` で送信、`Shift + Enter` で改行\n- 入力した原文を残し、整形した結果を少しずつ表示します。",
    ),
    (
        "画面設計",
        "狭い画面でも会話を読みやすくしたい。",
        "ウィンドウを狭めると、サイドバーを自動で折りたたみます。上部のボタンで表示する側を選べます。",
    ),
    (
        "検証計画",
        "デザインの確認項目は？",
        "### 確認項目\n日本語の折り返し、左右の幅調整、ライトとダークの配色を比較してください。\n\n```rust\nlet message = \"こんにちは、GPUI！\";\n```",
    ),
];

struct Session {
    input: Entity<Input>,
    transcript: Transcript,
}

struct Transcript {
    chat: Conversation,
    list: ListState,
}

impl Transcript {
    fn sample(question: &str, answer: &str) -> Self {
        let mut chat = Conversation::default();
        chat.begin_turn(question.into(), vec![]);
        chat.text(answer);
        chat.finish();
        Self::new(chat)
    }
    fn new(chat: Conversation) -> Self {
        let list = ListState::new(chat.messages.len(), ListAlignment::Top, px(180.));
        list.set_follow_mode(FollowMode::Tail);
        Self { chat, list }
    }

    fn start(&mut self, text: String) -> usize {
        let turn = self.chat.begin_turn(text, vec![]);
        self.list.splice(turn..turn, 1);
        self.list.set_follow_mode(FollowMode::Tail);
        turn
    }

    // 中止直後に再送しても、古いタイマーの断片を新しい回答に混ぜない。
    fn append(&mut self, turn: usize, chunk: &str, last: bool) -> bool {
        if !self.chat.active
            || turn + 1 != self.chat.reply_index.unwrap_or(self.chat.messages.len())
        {
            return false;
        }
        let index = self.chat.text(chunk);
        self.changed(index);
        if last {
            self.chat.finish();
        }
        !last
    }
    fn changed(&self, index: usize) {
        if self.list.item_count() == index {
            self.list.splice(index..index, 1);
        } else {
            self.list.remeasure_items(index..index + 1);
        }
    }
}

impl Preview {
    fn composer(cx: &mut Context<Self>) -> Entity<Input> {
        let input = cx.new(Input::new);
        cx.subscribe(&input, |this, source, _: &Submit, cx| {
            if this.sessions[this.selected].input == source {
                this.send(cx);
            }
        })
        .detach();
        input
    }
    fn send(&mut self, cx: &mut Context<Self>) {
        if self.live.is_some() {
            self.send_live(cx);
            return;
        }
        let i = self.selected;
        let session = &mut self.sessions[i];
        if session.transcript.chat.active {
            return;
        }
        let Some(text) = session.input.update(cx, Input::take) else {
            return;
        };
        let turn = session.transcript.start(text.clone());
        cx.notify();
        // Phase 2 では入力の Markdown 表示をローカルで再生し、Provider には送らない。
        cx.spawn(async move |this, cx| {
            let mut rest = text.as_str();
            let step = text.len().div_ceil(64).max(5);
            while !rest.is_empty() {
                cx.background_executor()
                    .timer(Duration::from_millis(34))
                    .await;
                let (chunk, tail) = rest.split_at(rest.floor_char_boundary(step));
                let more = this.update(cx, |this, cx| {
                    let more = this.sessions[i]
                        .transcript
                        .append(turn, chunk, tail.is_empty());
                    cx.notify();
                    more
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
                rest = tail;
            }
        })
        .detach();
    }
}

impl Render for Preview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let [bg, side, fg, muted, line, focus, blue, green] = if self.dark {
            [
                0x16191f, 0x1c2027, 0xe2e7ef, 0x9baaba, 0x333b47, 0x29394b, 0x91c9f7, 0x84d7be,
            ]
        } else {
            [
                0xffffff, 0xf6f8fa, 0x242d38, 0x546478, 0xdce3eb, 0xe0edf9, 0x155e98, 0x126956,
            ]
        }
        .map(rgb);
        let width = f32::from(window.viewport_size().width);
        let widths = self.panels.layout(width);
        let label = |s: &'static str| div().text_xs().text_color(muted).child(s);
        let button = |s: &'static str| {
            div()
                .id(s)
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .hover(move |d| d.bg(focus))
                .child(s)
        };
        if self
            .live
            .as_mut()
            .is_some_and(|l| std::mem::take(&mut l.focus))
        {
            window.focus(
                &self.sessions[self.selected].input.read(cx).focus_handle(cx),
                cx,
            );
        }
        let toggle = |i: usize, s| {
            button(s)
                .text_color(if widths[i] > 0. { blue } else { muted })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.panels.toggle(i, width);
                    cx.notify();
                }))
        };
        let grip = |i: usize| {
            div()
                .w(px(5.))
                .h_full()
                .flex_none()
                .cursor(CursorStyle::ResizeLeftRight)
                .bg(side)
                .hover(move |d| d.bg(blue))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, _| this.dragging = Some(i)),
                )
        };
        let panel = |i: usize| {
            div()
                .id(if i == 0 { "sessions" } else { "workspace" })
                .flex_none()
                .h_full()
                .w(px(widths[i]))
                .overflow_y_scroll()
                .bg(side)
                .p_4()
                .flex()
                .flex_col()
                .gap_3()
        };
        let index = self.selected;
        let session = &self.sessions[index];
        let active = session.transcript.chat.active;
        let live = self.live.as_ref();
        let blocked = active || live.is_some_and(|l| l.busy || l.id.is_empty());
        let view = cx.entity();
        let transcript = list(session.transcript.list.clone(), move |row, _, cx| {
            let this = view.read(cx);
            let message = &this.sessions[index].transcript.chat.messages[row];
            let block = div().w_full().min_w_0().mb_5().flex().flex_col().gap_1();
            match message.role {
                Role::User => block
                    .border_r_2()
                    .border_color(blue)
                    .pr_3()
                    .text_right()
                    .child(div().text_sm().text_color(blue).child("User"))
                    .child(message.text.clone()),
                Role::Agent => block
                    .border_l_2()
                    .border_color(green)
                    .pl_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(green)
                            .child(if this.live.is_some() { "fx" } else { "Preview" }),
                    )
                    .child(markdown::render(&message.text, this.dark)),
            }
            .when(!message.attachments.is_empty(), |d| {
                d.child(format!("画像 {} 件", message.attachments.len()))
            })
            .into_any_element()
        })
        .flex_1()
        .min_h_0()
        .w_full();
        let entry = |kind: &'static str, i: usize, text: String| {
            div()
                .id((kind, i))
                .flex_none()
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .hover(move |d| d.bg(focus))
                .child(text)
        };
        let left = if let Some(l) = live {
            panel(0)
                .child(label("SESSIONS"))
                .child(
                    button("＋ 新規")
                        .text_color(if blocked { muted } else { blue })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.request(ChatRequest::SwitchSession(
                                Provider::Fx,
                                None,
                                SessionSwitch::Ordinary,
                            ));
                            cx.notify();
                        })),
                )
                .child(button("一覧を更新").text_color(muted).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.request(ChatRequest::ListSessions);
                        cx.notify();
                    },
                )))
                .when(
                    l.can_fork() && !session.transcript.chat.messages.is_empty(),
                    |d| {
                        d.child(
                            button("ここから分岐")
                                .text_color(if blocked { muted } else { blue })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.fork();
                                    cx.notify();
                                })),
                        )
                    },
                )
                .children(l.rows.iter().enumerate().map(|(i, row)| {
                    let id = row.entry.id.clone();
                    let current = id == l.id;
                    entry(
                        "session",
                        i,
                        format!(
                            "{}{}",
                            row.tree.as_deref().unwrap_or_default(),
                            if row.title().is_empty() {
                                &id
                            } else {
                                row.title()
                            }
                        ),
                    )
                    .text_sm()
                    .when(current, |d| d.bg(focus).text_color(blue))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.request(ChatRequest::SwitchSession(
                            Provider::Fx,
                            Some(id.clone()),
                            SessionSwitch::Ordinary,
                        ));
                        cx.notify();
                    }))
                }))
        } else {
            panel(0)
                .child(label("SESSIONS"))
                .children(SESSIONS.iter().enumerate().map(|(i, (title, _, _))| {
                    button(title)
                        .when(i == self.selected, |d| d.bg(focus).text_color(blue))
                        .when(self.sessions[i].transcript.chat.active, |d| {
                            d.child("  ···")
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.selected = i;
                            window.focus(&this.sessions[i].input.read(cx).focus_handle(cx), cx);
                            cx.notify();
                        }))
                }))
        };
        let right = if let Some(l) = live {
            let pane = panel(1)
                .child(label("WORKSPACE  /  fx · auto"))
                .child(
                    div().text_sm().child(
                        std::env::current_dir()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default(),
                    ),
                )
                .child(
                    button("Git · Worktrees · Diff")
                        .on_click(cx.listener(|this, _, _, cx| this.tool(tools::Job::Git, cx))),
                )
                .child(
                    button("＋ Worktree")
                        .on_click(cx.listener(|this, _, _, cx| this.tool(tools::Job::Form, cx))),
                )
                .child(
                    button("Proposal Review")
                        .on_click(cx.listener(|this, _, _, cx| this.tool(tools::Job::Reviews, cx))),
                )
                .child(
                    button("Note")
                        .on_click(cx.listener(|this, _, _, cx| this.tool(tools::Job::Note, cx))),
                )
                .child(
                    button("Skills")
                        .on_click(cx.listener(|this, _, _, cx| this.tool(tools::Job::Skills, cx))),
                )
                .child(
                    button("AEL · Diff / Check")
                        .on_click(cx.listener(|this, _, _, cx| this.tool(tools::Job::Ael, cx))),
                )
                .child(label("SESSION"))
                .child(div().text_sm().child(l.id.clone()))
                .child(label("MODEL"));
            if let Some(m) = &l.models {
                pane.child(div().text_color(green).child(m.current.clone()))
                    .children(
                        m.choices
                            .iter()
                            .enumerate()
                            .filter(|(_, id)| **id != m.current)
                            .map(|(i, id)| {
                                let id = id.clone();
                                entry("model", i, id.clone())
                                    .text_sm()
                                    .text_color(if blocked { muted } else { blue })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.request(ChatRequest::SetModel(id.clone()));
                                        cx.notify();
                                    }))
                            }),
                    )
            } else {
                pane.child(label("モデル情報なし"))
            }
        } else {
            panel(1)
                .child(label("AGENTS  /  SAMPLE"))
                .children(
                    [
                        ("fx-core", "完了"),
                        ("fx-ui", "作業中"),
                        ("reviewer", "待機"),
                    ]
                    .map(|(id, state)| {
                        div().flex().justify_between().child(id).child(
                            div()
                                .text_sm()
                                .text_color(match state {
                                    "完了" => green,
                                    "作業中" => blue,
                                    _ => muted,
                                })
                                .child(state),
                        )
                    }),
                )
                .child(
                    div()
                        .mt_4()
                        .pt_4()
                        .border_t_1()
                        .border_color(line)
                        .child(label("TASKS  /  SAMPLE")),
                )
                .child("✓   共通基盤の調査")
                .child(div().text_color(blue).child("●   画面レイアウト"))
                .child(div().text_color(muted).child("○   デザイン確認"))
        };
        let chat = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .px_6()
            .py_4()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .child(
                        div().min_w_0().truncate().text_xl().child(
                            live.map(Live::title)
                                .unwrap_or_else(|| SESSIONS[index].0.into()),
                        ),
                    )
                    .child(
                        button("最新へ ↓")
                            .text_color(muted)
                            .text_sm()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sessions[this.selected]
                                    .transcript
                                    .list
                                    .set_follow_mode(FollowMode::Tail);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                if let Some((serial, (req, _))) =
                    live.and_then(|l| l.permission.as_ref().map(|p| (l.serial, p)))
                {
                    div()
                        .id(("permission", serial))
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(div().text_color(blue).child("fx   /   権限の確認"))
                        .child(
                            std::env::current_dir()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default(),
                        )
                        .child(div().flex_none().child(req.description.clone()))
                        .children(req.options.iter().enumerate().map(|(i, (_, name))| {
                            entry("choice", i, name.clone())
                                .bg(side)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.live.as_ref().is_some_and(|l| l.serial == serial) {
                                        this.answer(Some(i));
                                        cx.notify();
                                    }
                                }))
                        }))
                        .child(
                            button("許可せず中止").on_click(cx.listener(|this, _, _, cx| {
                                this.stop();
                                cx.notify();
                            })),
                        )
                        .into_any_element()
                } else if let Some(t) = self.team.as_ref().filter(|t| t.open) {
                    let revision = t.view.revision;
                    div()
                        .id("team-board")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_2()
                                .child(
                                    button("チャットに戻る").on_click(
                                        cx.listener(|this, _, _, cx| this.enable_team(cx)),
                                    ),
                                )
                                .child(button("＋ fx 担当").on_click(cx.listener(
                                    |this, _, window, cx| {
                                        if this.agent_form.take().is_none() {
                                            let fields: [Entity<Input>; 3] =
                                                std::array::from_fn(|_| cx.new(Input::new));
                                            window.focus(&fields[0].read(cx).focus_handle(cx), cx);
                                            this.agent_form = Some(fields);
                                        } else {
                                            window.focus(
                                                &this.sessions[0].input.read(cx).focus_handle(cx),
                                                cx,
                                            );
                                        }
                                        cx.notify();
                                    },
                                )))
                                .child(button("管理を終了・全員停止").on_click(cx.listener(
                                    |this, _, _, cx| {
                                        if this.team.as_ref().is_some_and(|t| {
                                            !t.busy && !t.planning && !t.view.locked
                                        }) {
                                            this.agent_form = None;
                                            let team = this.team.take().unwrap();
                                            cx.background_executor()
                                                .spawn(async move { team.shutdown() })
                                                .detach();
                                            cx.notify();
                                        }
                                    },
                                ))),
                        )
                        .child(div().flex_none().text_color(blue).child(if t.busy {
                            "処理中…".to_owned()
                        } else {
                            t.view.notice.clone()
                        }))
                        .when_some(self.agent_form.as_ref(), |d, fields| {
                            d.child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .flex_col()
                                    .bg(side)
                                    .rounded_md()
                                    .p_3()
                                    .gap_2()
                                    .children(
                                        fields
                                            .iter()
                                            .zip([
                                                "ID · 英数字、-、_",
                                                "役割 · 任意",
                                                "作業場所 · 空欄で現在のディレクトリ",
                                            ])
                                            .map(|(field, title)| {
                                                div()
                                                    .child(label(title))
                                                    .child(div().bg(bg).child(field.clone()))
                                            }),
                                    )
                                    .child(
                                        button("fx を登録（未起動）").text_color(blue).on_click(
                                            cx.listener(|this, _, _, cx| {
                                                if let (Some(fields), Some(t)) =
                                                    (&this.agent_form, &mut this.team)
                                                {
                                                    let values = fields
                                                        .each_ref()
                                                        .map(|f| f.read(cx).committed());
                                                    if let [Some(id), Some(role), Some(cwd)] =
                                                        values
                                                    {
                                                        t.add(
                                                            id.into(),
                                                            role.into(),
                                                            if cwd.is_empty() {
                                                                ".".into()
                                                            } else {
                                                                cwd.into()
                                                            },
                                                        );
                                                    } else {
                                                        t.view.notice =
                                                            "変換中の文字を確定してください".into();
                                                    }
                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    ),
                            )
                        })
                        .child(div().flex_none().text_sm().child(t.view.text.clone()))
                        .children(t.view.buttons.iter().enumerate().map(|(i, label)| {
                            entry("team-action", i, label.clone())
                                .bg(side)
                                .text_color(if t.busy || t.planning { muted } else { blue })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(t) = &mut this.team
                                        && t.view.revision == revision
                                    {
                                        t.click(i);
                                        cx.notify();
                                    }
                                }))
                        }))
                        .when_some(t.view.draft.clone(), |d, text| {
                            d.child(button("Solo の下書きへ").on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Some(t) = &mut this.team
                                        && t.view.revision == revision
                                        && !t.busy
                                        && !t.planning
                                        && this.sessions[0]
                                            .input
                                            .update(cx, |i, cx| i.fill(&text, cx))
                                    {
                                        t.mode = crate::tasks::team::Mode::Solo;
                                        t.open = false;
                                    } else if let Some(l) = &mut this.live {
                                        l.status = "入力欄を空にしてください".into();
                                    }
                                    cx.notify();
                                },
                            )))
                        })
                        .into_any_element()
                } else if self.tools.open {
                    self.tool_page(cx)
                } else {
                    transcript.into_any_element()
                },
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .border_t_1()
                    .border_b_1()
                    .border_color(line)
                    .py_3()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(div().text_color(blue).child("❯"))
                            .child(div().min_w_0().flex_1().child(session.input.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .when_some(self.team.as_ref(), |d, t| {
                                d.child(
                                    button(match t.mode {
                                        crate::tasks::team::Mode::Solo => "Solo",
                                        crate::tasks::team::Mode::Team => "Team",
                                        crate::tasks::team::Mode::Auto => "Auto",
                                    })
                                    .bg(focus)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            if let Some(t) = &mut this.team
                                                && !t.busy
                                                && !t.planning
                                                && !t.view.locked
                                            {
                                                t.mode = t.mode.next();
                                                cx.notify();
                                            }
                                        },
                                    )),
                                )
                            })
                            .child(label(if active {
                                "実行中 · ⌘. で停止"
                            } else {
                                "Enter 送信   ·   Shift + Enter 改行"
                            }))
                            .child(
                                button(if active {
                                    "停止"
                                } else if blocked {
                                    "待機中"
                                } else if live.is_some() {
                                    "fx に送信 ↵"
                                } else {
                                    "送信 ↵"
                                })
                                .bg(focus)
                                .text_color(blue)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        let session = &mut this.sessions[index];
                                        window.focus(&session.input.read(cx).focus_handle(cx), cx);
                                        if active {
                                            this.stop();
                                            cx.notify();
                                        } else {
                                            this.send(cx);
                                        }
                                    },
                                )),
                            ),
                    ),
            );
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .text_color(fg)
            .text_size(px(14.))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                if e.keystroke.modifiers.platform {
                    match e.keystroke.key.as_str() {
                        "b" => this.panels.toggle(0, width),
                        "j" => this.panels.toggle(1, width),
                        "." => {this.stop();},
                        "w" | "q" => cx.quit(),
                        _ => return,
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, _, cx| {
                if let Some(i) = this.dragging {
                    if e.pressed_button != Some(MouseButton::Left) {
                        this.dragging = None;
                        return;
                    }
                    let x = f32::from(e.position.x);
                    this.panels.preferred = i;
                    this.panels.widths[i] = (if i == 0 { x } else { width - x }).clamp(200., 420.);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = None),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = None),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .h(px(46.))
                    .border_b_1()
                    .border_color(line)
                    .child(toggle(0, "Sessions  ⌘B"))
                    .when(live.is_none(),|d|d.child("agent-desk   /   Local Preview"))
                    .when(live.is_some(),|d|d.child(button(if self.team.as_ref().is_some_and(|t|t.view.waiting>0){"Agents · 権限待ち"}else{"Agents"}).text_color(blue).on_click(cx.listener(|this,_,_,cx|this.enable_team(cx)))))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(button(if self.dark { "Light" } else { "Dark" }).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.dark = !this.dark;
                                    cx.notify();
                                }),
                            ))
                            .child(toggle(1, "Workspace  ⌘J")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .when(widths[0] > 0., |d| d.child(left).child(grip(0)))
                    .child(chat)
                    .when(widths[1] > 0., |d| d.child(grip(1)).child(right)),
            )
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(line)
                    .child(div().id("status").max_h(px(80.)).overflow_y_scroll().text_xs().text_color(muted).child(live.map(|l|l.status.clone()).unwrap_or_else(||"LOCAL    /    Markdown プレビュー    ·    外部送信なし    ·    履歴は終了時に消去".into()))),
            )
    }
}

#[test]
fn session_streams_remain_separate_and_ignore_stopped_turns() {
    let mut left = Transcript::sample("質問", "回答");
    let mut right = Transcript::sample("別の質問", "別の回答");
    let first = left.start("ひとつ目".into());
    let other = right.start("ふたつ目".into());
    assert!(left.append(first, "日本語", false));
    left.chat.finish();
    let next = left.start("**再送**".into());
    assert!(!left.append(first, "古い断片", true));
    assert!(left.chat.active);
    assert!(left.append(next, "**再", false));
    assert!(!right.append(other, "右", true));
    assert!(!left.append(next, "送**", true));
    assert_eq!(left.chat.messages[first + 1].text, "日本語");
    assert_eq!(left.chat.messages[next + 1].text, "**再送**");
    assert_eq!(right.chat.messages[other + 1].text, "右");
    for transcript in [&left, &right] {
        assert_eq!(transcript.list.item_count(), transcript.chat.messages.len());
        assert!(!transcript.chat.active);
    }
}

#[test]
fn history_does_not_force_follow_when_reading_older_messages() {
    let mut transcript = Transcript::sample("質問", "回答");
    let id = transcript.start("入力".into());
    transcript.list.pause_following_tail();
    transcript.append(id, "途中", false);
    transcript.append(id, "結果", true);
    assert!(!transcript.list.is_following_tail());
    assert_eq!(transcript.list.item_count(), 4);
}

#[test]
fn narrow_window_keeps_chat_and_restores_panels() {
    let mut p = Panels {
        widths: [240., 280.],
        visible: [true, true],
        preferred: 0,
    };
    assert_eq!(p.layout(640.), [240., 0.]);
    p.toggle(1, 640.);
    assert_eq!(p.layout(640.), [0., 260.]);
    assert_eq!(p.layout(1100.), [240., 280.]);
    p.toggle(0, 1100.);
    assert_eq!(p.layout(1100.), [0., 280.]);
}
