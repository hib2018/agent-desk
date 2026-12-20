use gpui::{
    App, Bounds, Context, CursorStyle, FocusHandle, KeyDownEvent, MouseButton, MouseMoveEvent,
    Window, WindowAppearance, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    gpui_platform::application().run(|cx: &mut App| {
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
            window.set_window_title("agent-desk · Preview");
            cx.new(|cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                Preview {
                    focus,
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
    panels: Panels,
    dragging: Option<usize>,
    selected: usize,
    dark: bool,
}

const SESSIONS: [(&str, &str, &str); 3] = [
    (
        "main",
        "GPUI への移行を進めたい。",
        "まずは会話を中心に、セッションと作業状況を左右に配置します。既存の TUI はそのまま利用できます。",
    ),
    (
        "画面設計",
        "狭い画面でも会話を読みやすくしたい。",
        "ウィンドウを狭めると、サイドバーを自動で折りたたみます。上部のボタンで表示する側を選べます。",
    ),
    (
        "検証計画",
        "デザインの確認項目は？",
        "日本語の折り返し、左右の幅調整、ライトとダークの配色を比較してください。",
    ),
];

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
        let (name, question, answer) = SESSIONS[self.selected];
        let left = panel(0)
            .child(label("SESSIONS"))
            .children(SESSIONS.iter().enumerate().map(|(i, (title, _, _))| {
                button(title)
                    .when(i == self.selected, |d| d.bg(focus).text_color(blue))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = i;
                        cx.notify();
                    }))
            }));
        let right = panel(1)
            .child(label("AGENTS  /  3"))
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
                    .child(label("TASKS")),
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
                    .id("transcript")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(label("CHAT"))
                    .child(div().text_xl().child(name))
                    .child(
                        div()
                            .mt_4()
                            .border_r_2()
                            .border_color(blue)
                            .pr_3()
                            .text_right()
                            .child(div().text_sm().text_color(blue).child("User"))
                            .child(question),
                    )
                    .child(
                        div()
                            .border_l_2()
                            .border_color(green)
                            .pl_3()
                            .child(div().text_sm().text_color(green).child("Agent"))
                            .child(answer),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .border_t_1()
                    .border_b_1()
                    .border_color(line)
                    .py_4()
                    .text_color(muted)
                    .child("❯   プレビューのみ · 送信は無効です"),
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
                        "w" | "q" => cx.quit(),
                        _ => return,
                    }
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
                    .child("agent-desk   /   Preview")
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
                        "DEMO    /    サンプルデータ     ·     Provider 未接続",
                    )),
            )
    }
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
