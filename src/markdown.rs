use ratatui::style::{Color, Modifier, Style};
use std::ops::Range;

type Styles = Vec<(Range<usize>, Style)>;

#[derive(Default)]
pub struct Markup {
    styles: Styles,
    replacements: Vec<(Range<usize>, &'static str)>,
}

const CODE: Style = Style::new().fg(Color::Cyan);
const DIM: Modifier = Modifier::DIM;

pub fn markup(text: &str) -> Markup {
    let mut markup = Markup::default();
    let mut lines = text.split_inclusive('\n').peekable();
    let mut offset = 0;
    let mut fence = None;
    let mut block_comment = false;
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let marker = trimmed.bytes().next().filter(|b| matches!(b, b'`' | b'~'));
        let count = marker.map_or(0, |marker| {
            trimmed.bytes().take_while(|&b| b == marker).count()
        });
        let end = offset + line.len();
        if let Some((opening, length, language)) = fence {
            let closing = indent <= 3
                && marker == Some(opening)
                && count >= length
                && trimmed[count..].trim().is_empty();
            if closing {
                markup.styles.push((offset..end, CODE.add_modifier(DIM)));
                markup.replacements.push((offset..end, ""));
                fence = None;
            } else {
                code_line(
                    line,
                    offset,
                    language,
                    &mut block_comment,
                    &mut markup.styles,
                );
            }
        } else if indent <= 3
            && count >= 3
            && (marker != Some(b'`') || !trimmed[count..].contains('`'))
        {
            let language = trimmed[count..].split_whitespace().next().unwrap_or("");
            fence = marker.map(|marker| (marker, count, language));
            block_comment = false;
            let header_end = offset + indent + count + trimmed[count..].len()
                - trimmed[count..].trim_start_matches([' ', '\t']).len();
            markup.replacements.push((
                offset..header_end,
                if language.is_empty() { "▸" } else { "▸ " },
            ));
            markup
                .styles
                .push((offset..end, CODE.add_modifier(Modifier::BOLD)));
        } else if indent >= 4 || line.starts_with('\t') {
            markup.styles.push((offset..end, CODE));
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
                let (end, rendered, color) = if heading {
                    let rest = &trimmed[marker_end..];
                    (
                        marker_end + rest.len() - rest.trim_start_matches([' ', '\t']).len(),
                        "",
                        Color::Magenta,
                    )
                } else if trimmed.starts_with('>') {
                    (marker_end, "│", Color::Cyan)
                } else if marker_end == 1 {
                    let tail = &trimmed[marker_end..];
                    let task = tail.trim_start_matches([' ', '\t']);
                    let len = marker_end + tail.len() - task.len() + 3;
                    if task.starts_with("[x] ") || task.starts_with("[X] ") {
                        (len, "☑", Color::Green)
                    } else if task.starts_with("[ ] ") {
                        (len, "☐", Color::Yellow)
                    } else {
                        (marker_end, "•", Color::Cyan)
                    }
                } else {
                    (marker_end, "", Color::Yellow)
                };
                if heading || marker_end == 1 {
                    markup.replacements.push((start..start + end, rendered));
                }
                markup
                    .styles
                    .push((start..start + marker_end, Style::new().fg(color)));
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
                Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD)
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
                &mut markup,
            );
            if setext {
                let underline = lines.next().unwrap();
                markup
                    .styles
                    .push((end..end + underline.len(), Style::new().add_modifier(DIM)));
                markup.replacements.push((end..end + underline.len(), ""));
                offset += underline.len();
            }
        }
        offset += line.len();
    }
    markup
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

fn inline(text: &str, offset: usize, base: Style, depth: usize, markup: &mut Markup) {
    let mut plain = 0;
    let mut at = 0;
    let push = |styles: &mut Styles, range: Range<usize>, style| {
        if !range.is_empty() && style != Style::new() {
            styles.push((offset + range.start..offset + range.end, style));
        }
    };
    if depth >= 6 {
        push(&mut markup.styles, 0..text.len(), base);
        return;
    }
    while at < text.len() {
        let rest = &text[at..];
        let first = rest.chars().next().unwrap();
        if first == '\\' && rest.as_bytes().get(1).is_some_and(u8::is_ascii_punctuation) {
            push(&mut markup.styles, plain..at, base);
            markup.replacements.push((offset + at..offset + at + 1, ""));
            plain = at;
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
            push(&mut markup.styles, plain..at, base);
            push(&mut markup.styles, at..at + open, base.add_modifier(DIM));
            markup
                .replacements
                .push((offset + at..offset + at + open, ""));
            let inner_style = base.patch(style);
            if recurse {
                inline(
                    &rest[open..close],
                    offset + at + open,
                    inner_style,
                    depth + 1,
                    markup,
                );
            } else if open < close {
                markup
                    .styles
                    .push((offset + at + open..offset + at + close, inner_style));
            }
            markup
                .replacements
                .push((offset + at + close..offset + at + end, ""));
            markup.styles.push((
                offset + at + close..offset + at + end,
                base.add_modifier(DIM),
            ));
            at += end;
            plain = at;
        } else {
            at += first.len_utf8();
        }
    }
    push(&mut markup.styles, plain..text.len(), base);
}

// 完全な言語パーサーではなく、よく使う言語の行内トークンと複数行コメントを色分けする。
fn code_line(
    line: &str,
    offset: usize,
    language: &str,
    block_comment: &mut bool,
    styles: &mut Styles,
) {
    let language = language.to_ascii_lowercase();
    let language = language.as_str();
    if language == "diff" || language == "patch" {
        let style = match line.as_bytes().first() {
            Some(b'+') => Style::new().fg(Color::Green),
            Some(b'-') => Style::new().fg(Color::Red),
            Some(b'@') => CODE,
            _ => Style::new(),
        };
        styles.push((offset..offset + line.len(), style));
        return;
    }
    let c_like = matches!(
        language,
        "rust"
            | "rs"
            | "js"
            | "javascript"
            | "jsx"
            | "ts"
            | "typescript"
            | "tsx"
            | "c"
            | "cpp"
            | "go"
            | "java"
            | "jsonc"
    );
    let hash = matches!(
        language,
        "py" | "python" | "sh" | "bash" | "zsh" | "shell" | "toml" | "yaml" | "yml"
    );
    if !c_like && !hash && language != "json" {
        return;
    }
    let mut at = 0;
    while at < line.len() {
        let rest = &line[at..];
        let first = rest.chars().next().unwrap();
        let (len, color) = if *block_comment || (c_like && rest.starts_with("/*")) {
            let start = if *block_comment { 0 } else { 2 };
            let end = rest[start..].find("*/").map(|end| start + end + 2);
            *block_comment = end.is_none();
            (end.unwrap_or(rest.len()), Some(Color::Blue))
        } else if (c_like && rest.starts_with("//")) || (hash && first == '#') {
            (rest.len(), Some(Color::Blue))
        } else if matches!(language, "rust" | "rs") && first == '\'' && {
            let ident = &rest[1..];
            let end = ident
                .find(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .unwrap_or(ident.len());
            end > 0 && !ident[end..].starts_with('\'')
        } {
            (1, Some(Color::Cyan))
        } else if matches!(first, '"' | '\'' | '`') {
            let mut escaped = false;
            let close = rest[first.len_utf8()..].char_indices().find_map(|(i, ch)| {
                let closing = !escaped && ch == first;
                escaped = !escaped && ch == '\\';
                closing.then_some(i + 2 * first.len_utf8())
            });
            (close.unwrap_or(rest.len()), Some(Color::Green))
        } else if first.is_alphanumeric() || first == '_' {
            let len = rest
                .find(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .unwrap_or(rest.len());
            let word = &rest[..len];
            let color = if first.is_ascii_digit() {
                Some(Color::Yellow)
            } else if matches!(
                word,
                "true"
                    | "false"
                    | "null"
                    | "True"
                    | "False"
                    | "None"
                    | "nil"
                    | "undefined"
                    | "Some"
                    | "Ok"
                    | "Err"
            ) {
                Some(Color::Yellow)
            } else if matches!(
                word,
                "fn" | "let"
                    | "mut"
                    | "const"
                    | "static"
                    | "var"
                    | "pub"
                    | "struct"
                    | "enum"
                    | "impl"
                    | "trait"
                    | "use"
                    | "mod"
                    | "def"
                    | "class"
                    | "function"
                    | "import"
                    | "export"
                    | "from"
                    | "async"
                    | "await"
                    | "type"
                    | "interface"
                    | "if"
                    | "else"
                    | "elif"
                    | "match"
                    | "case"
                    | "switch"
                    | "for"
                    | "in"
                    | "while"
                    | "loop"
                    | "return"
                    | "yield"
                    | "break"
                    | "continue"
                    | "try"
                    | "catch"
                    | "except"
                    | "raise"
                    | "with"
                    | "new"
                    | "self"
                    | "this"
                    | "then"
                    | "fi"
                    | "do"
                    | "done"
            ) {
                Some(Color::Magenta)
            } else if first.is_uppercase()
                || rest[len..].trim_start().starts_with(['(', '!'])
                || matches!(
                    line[..at].split_whitespace().next_back(),
                    Some("fn" | "def" | "function")
                )
            {
                Some(Color::Cyan)
            } else {
                None
            };
            (len, color)
        } else {
            (first.len_utf8(), None)
        };
        if let Some(color) = color {
            styles.push((offset + at..offset + at + len, Style::new().fg(color)));
        }
        at += len;
    }
}

impl Markup {
    pub fn style_at(&self, at: usize) -> Style {
        self.styles
            .get(self.styles.partition_point(|(range, _)| range.end <= at))
            .filter(|(range, _)| range.contains(&at))
            .map_or(Style::new(), |(_, style)| *style)
    }

    // 表示を置換しても、描画する各文字は引用判定に使う元の範囲を保持する。
    pub fn symbol<'a>(&self, source: &'a str, range: &Range<usize>) -> &'a str {
        self.replacements
            .get(
                self.replacements
                    .partition_point(|(edit, _)| edit.end <= range.start),
            )
            .filter(|(edit, _)| edit.contains(&range.start))
            .map_or(&source[range.clone()], |(edit, replacement)| {
                if edit.start == range.start {
                    replacement
                } else {
                    ""
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_code_tokens_without_confusing_strings_or_comments() {
        let source = "```rust\nfn log<'a>(n: i32) {\n  let text = \"// a string\"; // comment\n  /* open\n     let hidden = 1; */ let value = 42;\n}\n```\n```diff\n-old\n+new\n```";
        let markup = markup(source);
        let color = |text| markup.style_at(source.find(text).unwrap()).fg;
        assert_eq!(color("fn"), Some(Color::Magenta));
        assert_eq!(color("log"), Some(Color::Cyan));
        assert_eq!(color("a string"), Some(Color::Green));
        assert_eq!(color("comment"), Some(Color::Blue));
        assert_eq!(color("hidden"), Some(Color::Blue));
        assert_eq!(color("let value"), Some(Color::Magenta));
        assert_eq!(color("42"), Some(Color::Yellow));
        assert_eq!(color("-old"), Some(Color::Red));
        assert_eq!(color("+new"), Some(Color::Green));
    }

    #[test]
    fn recognizes_markup_without_styling_escapes_or_code_as_emphasis() {
        let source = "# Head\n1. **太字** _italic_ ~~old~~ [link](https://example.org/a(b)) ``x`y`` \\*literal*\n`**code**`\n~~~rust\n**not bold**\n~~~\nTitle\n-----\n";
        let markup = markup(source);
        let at = |text| markup.style_at(source.find(text).unwrap());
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
