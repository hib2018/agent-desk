mod input;
mod markdown;

use crate::{Role, chat::Conversation};
use gpui::{
    App, Bounds, Context, CursorStyle, Entity, FocusHandle, Focusable, FollowMode, KeyDownEvent,
    ListAlignment, ListState, MouseButton, MouseMoveEvent, Window, WindowAppearance, WindowBounds,
    WindowOptions, div, list, prelude::*, px, rgb, size,
};
use input::{Input, Submit};
use std::time::Duration;

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    gpui_platform::application().run(|cx: &mut App| {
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
        let opening = cx.open_window(options, |window, cx| {
            window.set_window_title("agent-desk · Local Preview");
            cx.new(|cx| {
                let focus = cx.focus_handle();
                let sessions = std::array::from_fn(|i| {
                    let input = cx.new(Input::new);
                    cx.subscribe(&input, move |this: &mut Preview, _, _: &Submit, cx| {
                        if this.selected == i {
                            this.send(cx);
                        }
                    })
                    .detach();
                    let (_, question, answer) = SESSIONS[i];
                    Session {
                        input,
                        transcript: Transcript::sample(question, answer),
                    }
                });
                window.focus(&sessions[0].input.read(cx).focus_handle(cx), cx);
                Preview {
                    focus,
                    sessions,
                    selected: 0,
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
    sessions: [Session; SESSIONS.len()],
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
        if self.list.item_count() == index {
            self.list.splice(index..index, 1);
        } else {
            self.list.remeasure_items(index..index + 1);
        }
        if last {
            self.chat.finish();
        }
        !last
    }
}

impl Preview {
    fn send(&mut self, cx: &mut Context<Self>) {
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
                    .child(div().text_sm().text_color(green).child("Preview"))
                    .child(markdown::render(&message.text, this.dark)),
            }
            .into_any_element()
        })
        .flex_1()
        .min_h_0()
        .w_full();
        let left = panel(0)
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
            }));
        let right = panel(1)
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
            .child(div().text_color(muted).child("○   デザイン確認"));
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
                    .child(div().text_xl().child(SESSIONS[index].0))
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
            .child(transcript)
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
                            .child(label(if active {
                                "表示中 · ⌘. で停止"
                            } else {
                                "Enter 送信   ·   Shift + Enter 改行"
                            }))
                            .child(
                                button(if active { "停止" } else { "送信 ↵" })
                                    .bg(focus)
                                    .text_color(blue)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let session = &mut this.sessions[index];
                                        window.focus(&session.input.read(cx).focus_handle(cx), cx);
                                        if active {
                                            session.transcript.chat.finish();
                                            cx.notify();
                                        } else {
                                            this.send(cx);
                                        }
                                    })),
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
                        "." => {this.sessions[this.selected].transcript.chat.finish();},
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
                    .child("agent-desk   /   Local Preview")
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
                    .child(label(
                        "LOCAL    /    Markdown プレビュー    ·    外部送信なし    ·    履歴は終了時に消去",
                    )),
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
