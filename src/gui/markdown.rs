use gpui::{Div, FontStyle, FontWeight, HighlightStyle, StyledText, div, prelude::*, px, rgb};
use std::ops::Range;

pub(super) fn render(text: &str, dark: bool) -> Div {
    let background = rgb(if dark { 0x1c2027 } else { 0xf6f8fa });
    let accent = rgb(if dark { 0x91c9f7 } else { 0x155e98 });
    let mut body = div().flex().flex_col().min_w_0().flex_none();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let row = div().min_w_0().flex_none();
        if let Some((marker, info)) = fence(line) {
            let code = fenced_code(&mut lines, marker);
            body = body.child(
                row.my_1()
                    .p_3()
                    .rounded_md()
                    .bg(background)
                    .when(!info.is_empty(), |d| {
                        d.child(div().text_xs().text_color(accent).child(info.to_owned()))
                    })
                    .child(div().font_family("Menlo").text_sm().child(code)),
            );
            continue;
        }
        if line.trim().is_empty() {
            body = body.child(row.h(px(8.)));
            continue;
        }
        let (row, content) = match block(line) {
            Block::Heading(level, text) => (
                row.mt_2()
                    .mb_1()
                    .font_weight(FontWeight::BOLD)
                    .text_size(px([23., 21., 19., 18., 17., 16.][level - 1])),
                text,
            ),
            Block::Quote(text) => (row.border_l_2().border_color(accent).pl_3(), text),
            Block::Item(indent, marker, text) => (
                row.flex().pl(px(indent as f32 * 8.)).gap_2().child(
                    div()
                        .flex_none()
                        .text_color(accent)
                        .child(marker.to_owned()),
                ),
                text,
            ),
            Block::Text(text) => (row, text),
        };
        let (text, styles) = inline(content, dark);
        let fonts = styles
            .iter()
            .filter(|(_, style)| style.background_color.is_some())
            .map(|(range, _)| (range.clone(), "Menlo".into()));
        let styled = StyledText::new(text)
            .with_font_family_overrides(fonts)
            .with_highlights(styles);
        body = body.child(row.child(div().min_w_0().child(styled)));
    }
    body
}

fn fence(line: &str) -> Option<(&str, &str)> {
    let s = line.trim_start_matches(' ');
    let ch = s.chars().next()?;
    if line.len() - s.len() > 3 || !matches!(ch, '`' | '~') {
        return None;
    }
    let tail = s.trim_start_matches(ch);
    let n = s.len() - tail.len();
    (n >= 3 && !(ch == '`' && tail.contains('`'))).then(|| (&s[..n], tail.trim()))
}

fn fenced_code(lines: &mut std::str::Lines<'_>, marker: &str) -> String {
    // 受信途中で閉じていなくても、残りはインライン記法を解釈せずに表示する。
    lines
        .take_while(|line| !matches!(fence(line), Some((end, "")) if end.starts_with(marker)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, PartialEq)]
enum Block<'a> {
    Heading(usize, &'a str),
    Quote(&'a str),
    Item(usize, &'a str, &'a str),
    Text(&'a str),
}

fn block(line: &str) -> Block<'_> {
    let s = line.trim_start_matches(' ');
    let indent = line.len() - s.len();
    let hashes = s.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && s[hashes..].starts_with([' ', '\t']) {
        return Block::Heading(hashes, s[hashes..].trim_start());
    }
    if let Some(quote) = s.strip_prefix('>') {
        return Block::Quote(quote.strip_prefix(' ').unwrap_or(quote));
    }
    if s.starts_with(['-', '*', '+']) && s[1..].starts_with([' ', '\t']) {
        let text = s[1..].trim_start();
        for (task, marker) in [("[x] ", "☑"), ("[X] ", "☑"), ("[ ] ", "☐")] {
            if let Some(text) = text.strip_prefix(task) {
                return Block::Item(indent, marker, text);
            }
        }
        return Block::Item(indent, "•", text);
    }
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&n) && s[n..].starts_with(['.', ')']) && s[n + 1..].starts_with([' ', '\t'])
    {
        return Block::Item(indent, &s[..=n], s[n + 1..].trim_start());
    }
    Block::Text(line)
}

type Highlights = Vec<(Range<usize>, HighlightStyle)>;

fn inline(mut s: &str, dark: bool) -> (String, Highlights) {
    let mut text = String::with_capacity(s.len());
    let mut styles = Vec::new();
    // 閉じ記号がない長い行で、同じ記号から末尾まで何度も探さない。
    let mut unmatched = Vec::new();
    while let Some(ch) = s.chars().next() {
        if ch == '\\' && s.as_bytes().get(1).is_some_and(u8::is_ascii_punctuation) {
            text.push(s.as_bytes()[1] as char);
            s = &s[2..];
            continue;
        }
        if !matches!(ch, '`' | '*' | '_' | '~')
            || (ch == '_' && text.ends_with(|c: char| c.is_ascii_alphanumeric()))
        {
            text.push(ch);
            s = &s[ch.len_utf8()..];
            continue;
        }
        let tail = s.trim_start_matches(ch);
        let marker = &s[..s.len() - tail.len()];
        let mut style = HighlightStyle::default();
        match marker {
            "**" | "__" => style.font_weight = Some(FontWeight::BOLD),
            "*" | "_" => style.font_style = Some(FontStyle::Italic),
            "~~" => {
                style.strikethrough = Some(gpui::StrikethroughStyle {
                    thickness: px(1.),
                    ..Default::default()
                })
            }
            _ if ch == '`' => {
                style.background_color = Some(rgb(if dark { 0x29394b } else { 0xe0edf9 }).into());
            }
            _ => {
                text.push_str(marker);
                s = tail;
                continue;
            }
        }
        if ch != '`' && (tail.starts_with(char::is_whitespace) || unmatched.contains(&marker)) {
            text.push_str(marker);
            s = tail;
            continue;
        }
        let close = tail.match_indices(marker).find(|&(at, _)| {
            !tail[..at].ends_with(ch)
                && !tail[at + marker.len()..].starts_with(ch)
                && (ch == '`' || !tail[..at].ends_with(char::is_whitespace))
        });
        if let Some((at, _)) = close {
            let start = text.len();
            text.push_str(&tail[..at]);
            styles.push((start..text.len(), style));
            s = &tail[at + marker.len()..];
        } else {
            text.push_str(marker);
            s = tail;
            if ch == '`' {
                text.push_str(tail);
                break;
            }
            unmatched.push(marker);
        }
    }
    (text, styles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn japanese_blocks() {
        assert_eq!(block("## 変更"), Block::Heading(2, "変更"));
        assert_eq!(block("> 引用"), Block::Quote("引用"));
        assert_eq!(block("  - [x] 済"), Block::Item(2, "☑", "済"));
        assert_eq!(block("12. 次"), Block::Item(0, "12.", "次"));
        assert_eq!(block("3.14"), Block::Text("3.14"));
    }

    #[test]
    fn fences_keep_indentation_and_partial_code() {
        let (marker, lang) = fence("  ````rust").unwrap();
        assert_eq!(lang, "rust");
        let mut lines = "  **日本**\n\n```\n~~~~\n`````\n本文".lines();
        assert_eq!(fenced_code(&mut lines, marker), "  **日本**\n\n```\n~~~~");
        assert_eq!(lines.next(), Some("本文"));
        assert_eq!(
            fenced_code(&mut "# 見出し\n  - 途中 ".lines(), "~~~"),
            "# 見出し\n  - 途中 "
        );
    }

    #[test]
    fn byte_ranges_follow_rendered_text() {
        let (s, runs) = inline("前**太字**と*斜体*、``a`**b**``後", true);
        assert_eq!(s, "前太字と斜体、a`**b**後");
        assert_eq!(&s[runs[0].0.clone()], "太字");
        assert_eq!(runs[1].1.font_style, Some(FontStyle::Italic));
        assert_eq!(&s[runs[2].0.clone()], "a`**b**");
    }

    #[test]
    fn streaming_markers_stay_visible() {
        for s in ["未完**日本語", "`途中**記号**", "a_b_c", "2 * 3 * 4"] {
            assert_eq!(inline(s, false), (s.to_owned(), vec![]));
        }
    }
}
