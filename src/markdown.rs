use ratatui::style::{Color, Modifier, Style};
use std::ops::Range;

pub type Styles = Vec<(Range<usize>, Style)>;

const CODE: Style = Style::new().fg(Color::Cyan);
const DIM: Modifier = Modifier::DIM;

// 記号は薄く残し、カーソルと引用が表示・編集の両方で同じ本文を参照できるようにする。
pub fn styles(text: &str) -> Styles {
    let mut styles = Vec::new();
    let mut lines = text.split_inclusive('\n').peekable();
    let mut offset = 0;
    let mut fence = None;
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let marker = trimmed.bytes().next().filter(|b| matches!(b, b'`' | b'~'));
        let count = marker.map_or(0, |marker| {
            trimmed.bytes().take_while(|&b| b == marker).count()
        });
        let end = offset + line.len();
        if let Some((opening, length)) = fence {
            let closing = indent <= 3
                && marker == Some(opening)
                && count >= length
                && trimmed[count..].trim().is_empty();
            styles.push((
                offset..end,
                if closing {
                    CODE.add_modifier(DIM)
                } else {
                    CODE
                },
            ));
            if closing {
                fence = None;
            }
        } else if indent <= 3
            && count >= 3
            && (marker != Some(b'`') || !trimmed[count..].contains('`'))
        {
            fence = marker.map(|marker| (marker, count));
            styles.push((offset..end, CODE.add_modifier(DIM)));
        } else if indent >= 4 || line.starts_with('\t') {
            styles.push((offset..end, CODE));
        } else {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            let heading = (1..=6).contains(&hashes)
                && (trimmed[hashes..].starts_with([' ', '\t'])
                    || trimmed[hashes..].trim_end().is_empty());
            let marker_end = if heading {
                hashes
            } else if trimmed.starts_with('>') {
                1
            } else if trimmed
                .as_bytes()
                .first()
                .is_some_and(|byte| matches!(byte, b'-' | b'+' | b'*'))
                && trimmed[1..].starts_with([' ', '\t'])
            {
                1
            } else {
                let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
                if (1..=9).contains(&digits)
                    && trimmed[digits..].starts_with(['.', ')'])
                    && trimmed[digits + 1..].starts_with([' ', '\t'])
                {
                    digits + 1
                } else {
                    0
                }
            };
            let start = offset + indent;
            if marker_end > 0 {
                styles.push((start..start + marker_end, Style::new().add_modifier(DIM)));
            }
            let setext = marker_end == 0
                && !trimmed.trim().is_empty()
                && lines.peek().is_some_and(|next| {
                    let core = next.trim();
                    !core.is_empty()
                        && (core.bytes().all(|b| b == b'=') || core.bytes().all(|b| b == b'-'))
                        && next.len() - next.trim_start_matches(' ').len() <= 3
                });
            let base = if heading || setext {
                Style::new().add_modifier(Modifier::BOLD)
            } else if trimmed.starts_with('>') {
                Style::new().fg(Color::Gray)
            } else {
                Style::new()
            };
            inline(
                &trimmed[marker_end..],
                start + marker_end,
                base,
                0,
                &mut styles,
            );
            if setext {
                let underline = lines.next().unwrap();
                styles.push((end..end + underline.len(), Style::new().add_modifier(DIM)));
                offset += underline.len();
            }
        }
        offset += line.len();
    }
    styles
}

fn closing_mark(text: &str, marker: &str) -> Option<usize> {
    text.match_indices(marker).map(|(at, _)| at).find(|&at| {
        let prefix = &text[..at];
        !prefix.is_empty()
            && !prefix.ends_with(char::is_whitespace)
            && prefix.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 0
            && (marker != "_" || !text[at + 1..].starts_with(char::is_alphanumeric))
    })
}

fn inline(text: &str, offset: usize, base: Style, depth: usize, styles: &mut Styles) {
    let mut plain = 0;
    let mut at = 0;
    let push = |styles: &mut Styles, range: Range<usize>, style| {
        if !range.is_empty() && style != Style::new() {
            styles.push((offset + range.start..offset + range.end, style));
        }
    };
    if depth >= 6 {
        push(styles, 0..text.len(), base);
        return;
    }
    while at < text.len() {
        let rest = &text[at..];
        let first = rest.chars().next().unwrap();
        if first == '\\' && rest.as_bytes().get(1).is_some_and(u8::is_ascii_punctuation) {
            at += 2;
            continue;
        }
        let token = if first == '`' {
            let count = rest.bytes().take_while(|&b| b == b'`').count();
            let tail = &rest[count..];
            let close = tail.match_indices(&rest[..count]).find(|&(at, _)| {
                tail.as_bytes().get(at + count) != Some(&b'`')
                    && (at == 0 || tail.as_bytes()[at - 1] != b'`')
            });
            if close.is_none() {
                at += count;
                continue;
            }
            close.map(|(at, _)| (count, count + at, count + at + count, CODE, false))
        } else if let Some(label) = rest.strip_prefix('[') {
            label.find("](").and_then(|end| {
                let close_label = end + 1;
                let target = &rest[close_label + 2..];
                let mut depth = 0;
                let end = target.char_indices().find_map(|(at, ch)| match ch {
                    '(' => {
                        depth += 1;
                        None
                    }
                    ')' if depth == 0 => Some(at),
                    ')' => {
                        depth -= 1;
                        None
                    }
                    _ => None,
                })?;
                Some((
                    1,
                    close_label,
                    close_label + 3 + end,
                    Style::new()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::UNDERLINED),
                    true,
                ))
            })
        } else {
            let marks = [
                ("***", Modifier::BOLD | Modifier::ITALIC),
                ("___", Modifier::BOLD | Modifier::ITALIC),
                ("**", Modifier::BOLD),
                ("__", Modifier::BOLD),
                ("~~", Modifier::CROSSED_OUT),
                ("*", Modifier::ITALIC),
                ("_", Modifier::ITALIC),
            ];
            marks
                .into_iter()
                .find(|(mark, _)| rest.starts_with(mark))
                .and_then(|(mark, modifier)| {
                    let tail = &rest[mark.len()..];
                    if tail.starts_with(char::is_whitespace)
                        || (mark.starts_with('_') && text[..at].ends_with(char::is_alphanumeric))
                    {
                        return None;
                    }
                    let end = mark.len() + closing_mark(tail, mark)?;
                    Some((
                        mark.len(),
                        end,
                        end + mark.len(),
                        Style::new().add_modifier(modifier),
                        true,
                    ))
                })
        };
        if let Some((open, close, end, style, recurse)) = token {
            push(styles, plain..at, base);
            push(styles, at..at + open, base.add_modifier(DIM));
            let inner_style = base.patch(style);
            if recurse {
                inline(
                    &rest[open..close],
                    offset + at + open,
                    inner_style,
                    depth + 1,
                    styles,
                );
            } else if open < close {
                styles.push((offset + at + open..offset + at + close, inner_style));
            }
            styles.push((
                offset + at + close..offset + at + end,
                base.add_modifier(DIM),
            ));
            at += end;
            plain = at;
        } else {
            at += first.len_utf8();
        }
    }
    push(styles, plain..text.len(), base);
}

pub fn style_at(styles: &Styles, at: usize) -> Style {
    styles
        .get(styles.partition_point(|(range, _)| range.end <= at))
        .filter(|(range, _)| range.contains(&at))
        .map_or(Style::new(), |(_, style)| *style)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_markup_without_styling_escapes_or_code_as_emphasis() {
        let source = "# Head\n1. **太字** _italic_ ~~old~~ [link](https://example.org/a(b)) ``x`y`` \\*literal*\n`**code**`\n~~~rust\n**not bold**\n~~~\nTitle\n-----\n";
        let markup = styles(source);
        let at = |text| style_at(&markup, source.find(text).unwrap());
        assert!(at("Head").add_modifier.contains(Modifier::BOLD));
        assert!(at("太字").add_modifier.contains(Modifier::BOLD));
        assert!(at("italic").add_modifier.contains(Modifier::ITALIC));
        assert!(at("old").add_modifier.contains(Modifier::CROSSED_OUT));
        assert!(at("link").add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(at("x`y").fg, Some(Color::Cyan));
        assert_eq!(at("literal"), Style::new());
        assert_eq!(at("code").fg, Some(Color::Cyan));
        assert!(!at("not bold").add_modifier.contains(Modifier::BOLD));
        assert!(at("Title").add_modifier.contains(Modifier::BOLD));
    }
}
