use std::ops::Range;

use gpui::{
    App, AvailableSpace, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, InspectorElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent, Pixels,
    Point, SharedString, Style, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window,
    WrappedLine, actions, div, fill, point, prelude::*, px, relative, size,
};

const KEYS: &str = "AgentDeskInput";
const MAX_ROWS: usize = 6;

actions!(
    agent_desk_input,
    [
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectAll,
        Backspace,
        Delete,
        Copy,
        Cut,
        Paste,
        Newline,
        Send
    ]
);

pub(super) fn bind(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("left", Left, Some(KEYS)),
        KeyBinding::new("right", Right, Some(KEYS)),
        KeyBinding::new("up", Up, Some(KEYS)),
        KeyBinding::new("down", Down, Some(KEYS)),
        KeyBinding::new("shift-left", SelectLeft, Some(KEYS)),
        KeyBinding::new("shift-right", SelectRight, Some(KEYS)),
        KeyBinding::new("shift-up", SelectUp, Some(KEYS)),
        KeyBinding::new("shift-down", SelectDown, Some(KEYS)),
        KeyBinding::new("cmd-a", SelectAll, Some(KEYS)),
        KeyBinding::new("backspace", Backspace, Some(KEYS)),
        KeyBinding::new("delete", Delete, Some(KEYS)),
        KeyBinding::new("cmd-c", Copy, Some(KEYS)),
        KeyBinding::new("cmd-x", Cut, Some(KEYS)),
        KeyBinding::new("cmd-v", Paste, Some(KEYS)),
        KeyBinding::new("shift-enter", Newline, Some(KEYS)),
        KeyBinding::new("enter", Send, Some(KEYS)),
    ]);
}

pub(super) struct Submit;

#[derive(Default)]
struct Buffer {
    text: String,
    anchor: usize,
    cursor: usize,
    marked: Option<Range<usize>>,
}

impl Buffer {
    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    fn select(&mut self, cursor: usize, extend: bool) {
        self.cursor = cursor;
        if !extend {
            self.anchor = cursor;
        }
    }

    fn range_utf16(&self, range: Range<usize>) -> Range<usize> {
        self.text[..range.start].encode_utf16().count()
            ..self.text[..range.end].encode_utf16().count()
    }

    fn replace(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        mark: Option<Option<Range<usize>>>,
    ) {
        let range = range
            .map(|r| byte_range(&self.text, r))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        let start = range.start;
        let end = start + text.len();
        self.text.replace_range(range, text);
        self.marked = (mark.is_some() && !text.is_empty()).then_some(start..end);
        // IME の選択範囲は文書先頭ではなく、今回挿入した文字列からの相対位置。
        let selection = mark.flatten().map(|r| byte_range(text, r));
        (self.anchor, self.cursor) =
            selection.map_or((end, end), |r| (start + r.start, start + r.end));
    }

    fn adjacent(&self, index: usize, forward: bool) -> usize {
        // shortcut: Unicode スカラー単位で移動し、結合文字の一括編集が必要になったら書記素境界を使う。
        if forward {
            self.text[index..]
                .chars()
                .next()
                .map_or(index, |c| index + c.len_utf8())
        } else {
            self.text[..index]
                .char_indices()
                .next_back()
                .map_or(0, |(at, _)| at)
        }
    }

    fn take(&mut self) -> Option<String> {
        if self.marked.is_some() || self.text.trim().is_empty() {
            return None;
        }
        Some(std::mem::take(self).text)
    }
}

fn byte_range(text: &str, range: Range<usize>) -> Range<usize> {
    fn boundary(text: &str, offset: usize, round_up: bool) -> usize {
        let mut units = 0;
        for (index, ch) in text.char_indices() {
            if offset == units {
                return index;
            }
            units += ch.len_utf16();
            if offset < units {
                return if round_up {
                    index + ch.len_utf8()
                } else {
                    index
                };
            }
        }
        text.len()
    }
    let start = boundary(text, range.start, false);
    // 不正なサロゲート中間位置では、空の選択を広げず、置換範囲は文字全体に丸める。
    if range.end <= range.start {
        start..start
    } else {
        start..boundary(text, range.end, true)
    }
}

pub(super) struct Input {
    focus: FocusHandle,
    buffer: Buffer,
    layout: Option<Layout>,
    scroll: Pixels,
    vertical_x: Option<Pixels>,
}

impl Input {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            buffer: Buffer::default(),
            layout: None,
            scroll: px(0.),
            vertical_x: None,
        }
    }

    pub(super) fn prepend_skill(&mut self, name: &str, cx: &mut Context<Self>) -> bool {
        if self.buffer.marked.is_some() {
            return false;
        }
        self.buffer.replace(Some(0..0), &format!("${name} "), None);
        self.layout = None;
        self.vertical_x = None;
        cx.notify();
        true
    }

    pub(super) fn fill(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        if !self.buffer.text.is_empty() || self.buffer.marked.is_some() {
            return false;
        }
        self.buffer.replace(None, text, None);
        self.layout = None;
        self.vertical_x = None;
        cx.notify();
        true
    }

    pub(super) fn committed(&self) -> Option<&str> {
        self.buffer.marked.is_none().then_some(&self.buffer.text)
    }

    pub(super) fn draft(&self) -> Option<&str> {
        self.committed().filter(|text| !text.trim().is_empty())
    }

    pub(super) fn take(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let text = self.buffer.take()?;
        self.layout = None;
        self.scroll = px(0.);
        self.vertical_x = None;
        cx.notify();
        Some(text)
    }

    fn changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.layout = None;
        self.vertical_x = None;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn select(&mut self, offset: usize, extend: bool, window: &Window, cx: &mut Context<Self>) {
        let mut offset = offset.min(self.buffer.text.len());
        while !self.buffer.text.is_char_boundary(offset) {
            offset -= 1;
        }
        self.buffer.select(offset, extend);
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn horizontal(&mut self, forward: bool, extend: bool, window: &Window, cx: &mut Context<Self>) {
        if self.buffer.marked.is_some() {
            return;
        }
        let range = self.buffer.selection();
        let offset = if extend || range.is_empty() {
            self.buffer.adjacent(self.buffer.cursor, forward)
        } else if forward {
            range.end
        } else {
            range.start
        };
        self.vertical_x = None;
        self.select(offset, extend, window, cx);
    }

    fn vertical(&mut self, down: bool, extend: bool, window: &Window, cx: &mut Context<Self>) {
        if self.buffer.marked.is_some() {
            return;
        }
        let Some(layout) = &self.layout else { return };
        let row = layout.row_for(self.buffer.cursor);
        let x = *self
            .vertical_x
            .get_or_insert_with(|| layout.x(row, self.buffer.cursor));
        let offset = if down && row + 1 == layout.rows.len() {
            self.buffer.text.len()
        } else if !down && row == 0 {
            0
        } else {
            layout.index(if down { row + 1 } else { row - 1 }, x)
        };
        self.select(offset, extend, window, cx);
    }

    fn delete(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.marked.is_some() {
            return;
        }
        if self.buffer.selection().is_empty() {
            self.buffer.anchor = self.buffer.adjacent(self.buffer.cursor, forward);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn clipboard(&mut self, cut: bool, window: &mut Window, cx: &mut Context<Self>) {
        let selection = self.buffer.selection();
        if self.buffer.marked.is_none() && !selection.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.buffer.text[selection].to_owned(),
            ));
            if cut {
                self.replace_text_in_range(None, "", window, cx);
            }
        }
    }

    fn click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if self.buffer.marked.is_none()
            && let Some(index) = self.layout.as_ref().and_then(|l| l.at(event.position))
        {
            self.vertical_x = None;
            self.select(index, event.modifiers.shift, window, cx);
        }
    }
}

impl Focusable for Input {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<Submit> for Input {}

impl EntityInputHandler for Input {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = byte_range(&self.buffer.text, range);
        *actual = Some(self.buffer.range_utf16(range.clone()));
        Some(self.buffer.text[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.buffer.range_utf16(self.buffer.selection()),
            reversed: self.buffer.cursor < self.buffer.anchor,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = byte_range(&self.buffer.text, range);
        self.buffer.anchor = range.start;
        self.vertical_x = None;
        self.select(range.end, true, window, cx);
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.buffer.text.encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.buffer
            .marked
            .clone()
            .map(|range| self.buffer.range_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.marked = None;
        self.changed(window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.buffer.replace(range, text, None);
        self.changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.buffer.replace(range, text, Some(selection));
        self.changed(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.selection_bounds_for_range(range, bounds, window, cx)
            .into_iter()
            .next()
    }

    fn selection_bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let range = byte_range(&self.buffer.text, range);
        self.layout
            .as_ref()
            .map_or_else(Vec::new, |l| l.rects(range))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let index = self.layout.as_ref()?.at(point)?;
        let mut index = index.min(self.buffer.text.len());
        while !self.buffer.text.is_char_boundary(index) {
            index -= 1;
        }
        Some(self.buffer.text[..index].encode_utf16().count())
    }
}

impl Render for Input {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .min_w_0()
            .px_2()
            .py_1()
            .key_context(KEYS)
            .track_focus(&self.focus)
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::click))
            .on_action(cx.listener(|this, _: &Left, w, cx| this.horizontal(false, false, w, cx)))
            .on_action(cx.listener(|this, _: &Right, w, cx| this.horizontal(true, false, w, cx)))
            .on_action(
                cx.listener(|this, _: &SelectLeft, w, cx| this.horizontal(false, true, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectRight, w, cx| this.horizontal(true, true, w, cx)),
            )
            .on_action(cx.listener(|this, _: &Up, w, cx| this.vertical(false, false, w, cx)))
            .on_action(cx.listener(|this, _: &Down, w, cx| this.vertical(true, false, w, cx)))
            .on_action(cx.listener(|this, _: &SelectUp, w, cx| this.vertical(false, true, w, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, w, cx| this.vertical(true, true, w, cx)))
            .on_action(cx.listener(|this, _: &SelectAll, w, cx| {
                if this.buffer.marked.is_none() {
                    this.buffer.anchor = 0;
                    this.vertical_x = None;
                    this.select(this.buffer.text.len(), true, w, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Backspace, w, cx| this.delete(false, w, cx)))
            .on_action(cx.listener(|this, _: &Delete, w, cx| this.delete(true, w, cx)))
            .on_action(cx.listener(|this, _: &Copy, w, cx| this.clipboard(false, w, cx)))
            .on_action(cx.listener(|this, _: &Cut, w, cx| this.clipboard(true, w, cx)))
            .on_action(cx.listener(|this, _: &Paste, w, cx| {
                if this.buffer.marked.is_none()
                    && let Some(text) = cx.read_from_clipboard().and_then(|i| i.text())
                {
                    this.replace_text_in_range(
                        None,
                        &text.replace("\r\n", "\n").replace('\r', "\n"),
                        w,
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &Newline, w, cx| {
                if this.buffer.marked.is_none() {
                    this.replace_text_in_range(None, "\n", w, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Send, _, cx| {
                if this.buffer.marked.is_none() {
                    cx.emit(Submit);
                }
            }))
            .child(TextElement(cx.entity()))
    }
}

struct Row {
    line: usize,
    line_start: usize,
    local_row: usize,
    range: Range<usize>,
}

struct Layout {
    lines: Vec<WrappedLine>,
    rows: Vec<Row>,
    bounds: Bounds<Pixels>,
    height: Pixels,
    scroll: Pixels,
}

impl Layout {
    fn row_for(&self, index: usize) -> usize {
        self.rows
            .partition_point(|row| row.range.start <= index)
            .saturating_sub(1)
    }

    fn x(&self, row: usize, index: usize) -> Pixels {
        let row = &self.rows[row];
        let start = row.line_start;
        let line = &self.lines[row.line].unwrapped_layout;
        line.x_for_index(index - start) - line.x_for_index(row.range.start - start)
    }

    fn index(&self, row: usize, x: Pixels) -> usize {
        let row = &self.rows[row];
        let start = row.line_start;
        let p = point(x, self.height * row.local_row);
        let index = self.lines[row.line]
            .closest_index_for_position(p, self.height)
            .unwrap_or_else(|i| i);
        (start + index).clamp(row.range.start, row.range.end)
    }

    fn at(&self, position: Point<Pixels>) -> Option<usize> {
        let p = self.bounds.localize(&position)?;
        let row = ((p.y + self.scroll) / self.height) as usize;
        Some(self.index(row.min(self.rows.len() - 1), p.x))
    }

    fn rects(&self, range: Range<usize>) -> Vec<Bounds<Pixels>> {
        if self.rows.is_empty() {
            return Vec::new();
        }
        let first = self.row_for(range.start);
        let last = if range.is_empty() {
            first
        } else {
            self.row_for(range.end - 1)
        };
        (first..=last)
            .filter_map(|i| {
                let row = &self.rows[i];
                let y = self.bounds.top() + self.height * i - self.scroll;
                if y >= self.bounds.bottom() || y + self.height <= self.bounds.top() {
                    return None;
                }
                let start = self.x(i, range.start.max(row.range.start));
                let end = self.x(i, range.end.min(row.range.end));
                Some(Bounds::new(
                    point(self.bounds.left() + start.min(end), y),
                    size((end - start).abs().max(px(1.)), self.height),
                ))
            })
            .collect()
    }
}

struct TextElement(Entity<Input>);

fn shape(
    input: &Input,
    width: Pixels,
    style: &gpui::TextStyle,
    window: &Window,
) -> Vec<WrappedLine> {
    let text: SharedString = input.buffer.text.clone().into();
    let run = TextRun {
        len: text.len(),
        font: style.font(),
        color: style.color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let runs = if let Some(marked) = &input.buffer.marked {
        vec![
            TextRun {
                len: marked.start,
                ..run.clone()
            },
            TextRun {
                len: marked.len(),
                underline: Some(UnderlineStyle {
                    color: Some(run.color),
                    thickness: px(1.),
                    wavy: false,
                }),
                ..run.clone()
            },
            TextRun {
                len: text.len() - marked.end,
                ..run
            },
        ]
    } else {
        vec![run]
    };
    window
        .text_system()
        .shape_text(
            text,
            style.font_size.to_pixels(window.rem_size()),
            &runs,
            Some(width),
            None,
        )
        .map(|lines| lines.into_iter().collect())
        .unwrap_or_default()
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<Layout>;

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let input = self.0.clone();
        let height = window.line_height().max(px(1.));
        let text_style = window.text_style();
        let id = window.request_measured_layout(style, move |known, available, window, cx| {
            let width = known
                .width
                .or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                })
                .unwrap_or(px(300.))
                .max(px(1.));
            let rows = shape(input.read(cx), width, &text_style, window)
                .iter()
                .map(|l| l.wrap_boundaries().len() + 1)
                .sum::<usize>();
            size(width, height * rows.clamp(1, MAX_ROWS))
        });
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Layout> {
        let input = self.0.read(cx);
        let lines = shape(
            input,
            bounds.size.width.max(px(1.)),
            &window.text_style(),
            window,
        );
        let mut rows = Vec::new();
        let mut offset = 0;
        for (i, line) in lines.iter().enumerate() {
            let mut start = offset;
            for (local_row, end) in line
                .wrap_boundaries()
                .iter()
                .map(|b| line.runs()[b.run_ix].glyphs[b.glyph_ix].index)
                .chain([line.len()])
                .enumerate()
            {
                let end = offset + end;
                rows.push(Row {
                    line: i,
                    line_start: offset,
                    local_row,
                    range: start..end,
                });
                start = end;
            }
            offset += line.len() + 1;
        }
        if rows.is_empty() {
            return None;
        }
        let height = window.line_height().max(px(1.));
        let mut layout = Layout {
            lines,
            rows,
            bounds,
            height,
            scroll: px(0.),
        };
        let caret = height * layout.row_for(input.buffer.cursor);
        let max_scroll = (height * layout.rows.len() - bounds.size.height).max(px(0.));
        layout.scroll = input
            .scroll
            .min(caret)
            .max(caret + height - bounds.size.height)
            .clamp(px(0.), max_scroll);
        Some(layout)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        state: &mut Option<Layout>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let input = self.0.read(cx);
        let focus = input.focus.clone();
        let range = input.buffer.selection();
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.0.clone()), cx);
        let Some(layout) = state.take() else { return };
        let color = window.text_style().color;
        let focused = focus.is_focused(window);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            if focused && !range.is_empty() {
                for rect in layout.rects(range.clone()) {
                    window.paint_quad(fill(rect, color.opacity(0.21)));
                }
            }
            let mut y = bounds.top() - layout.scroll;
            for line in &layout.lines {
                let next_y = y + line.size(layout.height).height;
                if y < bounds.bottom() && next_y > bounds.top() {
                    let _ = line.paint(
                        point(bounds.left(), y),
                        layout.height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
                y = next_y;
            }
            if focused && range.is_empty() {
                for rect in layout.rects(range) {
                    window.paint_quad(fill(rect, color));
                }
            }
        });
        self.0.update(cx, |input, _| {
            input.scroll = layout.scroll;
            input.layout = Some(layout);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_ranges_snap_around_surrogates_and_clamp() {
        let buffer = Buffer {
            text: "A🙂漢\n".into(),
            ..Buffer::default()
        };
        assert_eq!(byte_range(&buffer.text, 1..3), 1..5);
        assert_eq!(byte_range(&buffer.text, 2..2), 1..1);
        assert_eq!(byte_range(&buffer.text, 2..3), 1..5);
        assert_eq!(byte_range(&buffer.text, 3..99), 5..9);
        assert_eq!(buffer.range_utf16(1..5), 1..3);
        assert_eq!(buffer.adjacent(5, false), 1);
        assert_eq!(buffer.adjacent(1, true), 5);
    }

    #[test]
    fn marked_selection_is_relative_and_only_committed_multiline_text_can_be_taken() {
        let mut buffer = Buffer {
            text: "前🙂後".into(),
            ..Buffer::default()
        };
        buffer.replace(Some(1..3), "あ🙂", Some(Some(1..3)));
        assert_eq!(buffer.text, "前あ🙂後");
        assert_eq!(buffer.marked, Some(3..10));
        assert_eq!(buffer.selection(), 6..10);
        assert_eq!(buffer.take(), None);
        buffer.replace(None, "日本\n語", None);
        assert_eq!(buffer.take().as_deref(), Some("前日本\n語後"));
        assert_eq!(buffer.selection(), 0..0);
        buffer.replace(None, " \n ", None);
        assert_eq!(buffer.take(), None);
    }
}
