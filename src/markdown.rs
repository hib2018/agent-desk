use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::borrow::Cow;
use std::ops::Range;

type Styles = Vec<(Range<usize>, Style)>;

#[derive(Default)]
pub struct Markup {
    styles: Styles,
    replacements: Vec<(Range<usize>, &'static str)>,
    tables: Vec<TableRow>,
    pub links: Vec<Link>,
}

pub type TableGlyph = (Option<Range<usize>>, Span<'static>);

pub struct TableRow {
    source: Range<usize>,
    pub lines: Vec<Vec<TableGlyph>>,
}

pub struct Link {
    pub source: Range<usize>,
    pub target: Range<usize>,
    pub image: bool,
}

const CODE: Style = Style::new().fg(Color::Cyan);
const DIM: Modifier = Modifier::DIM;

pub fn markup(text: &str) -> Markup {
    markup_at_width(text, 0)
}

pub fn markup_at_width(text: &str, width: usize) -> Markup {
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
        if width > 0
            && fence.is_none()
            && indent <= 3
            && let Some(consumed) = align_table(line, lines.clone(), offset, width, &mut markup)
        {
            offset = end;
            for next in lines.by_ref().take(consumed) {
                offset += next.len();
            }
            continue;
        }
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

fn table_cells(line: &str) -> Option<Vec<&str>> {
    let body = line.trim().strip_prefix('|')?.strip_suffix('|')?;
    let mut start = 0;
    let mut cells = Vec::new();
    for (at, _) in body.match_indices('|') {
        if body[..at]
            .bytes()
            .rev()
            .take_while(|&byte| byte == b'\\')
            .count()
            % 2
            == 0
        {
            cells.push(body[start..at].trim());
            start = at + 1;
        }
    }
    cells.push(body[start..].trim());
    (cells.len() >= 2).then_some(cells)
}

fn align_table<'a>(
    header: &'a str,
    mut following: impl Iterator<Item = &'a str>,
    offset: usize,
    width: usize,
    markup: &mut Markup,
) -> Option<usize> {
    let headings = table_cells(header)?;
    let separator = following.next()?;
    let marks = table_cells(separator)?;
    if headings.len() != marks.len()
        || !marks.iter().all(|mark| {
            let core = mark.trim_matches(':');
            core.len() >= 3 && core.bytes().all(|byte| byte == b'-')
        })
    {
        return None;
    }
    let mut data = vec![(header, headings)];
    for (line, cells) in following.map_while(|line| table_cells(line).map(|cells| (line, cells))) {
        if cells.len() != marks.len() || data.len() == 256 {
            break;
        }
        data.push((line, cells));
    }
    let count = marks.len();
    let padding = usize::from(width >= 5 * count + 1);
    let available = width.checked_sub((1 + 2 * padding) * count + 1)?;
    let minimum = if padding == 1 { 3 } else { 2 };
    if available < minimum * count {
        return None;
    }

    let mut columns = vec![minimum; count];
    let mut rows = Vec::new();
    let mut rich = Markup::default();
    let mut at = offset;
    let mut separator_start = 0;
    for (row, (line, cells)) in data.iter().enumerate() {
        let end = at + line.len();
        let rendered: Vec<_> = cells
            .iter()
            .zip(&mut columns)
            .map(|(cell, column)| {
                let start = at + line.substr_range(cell).unwrap().start;
                let base = if row == 0 {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                };
                inline(cell, start, base, 0, &mut rich);
                let mut glyphs = Vec::new();
                let mut width = 0;
                for glyph in Span::raw(*cell).styled_graphemes(Style::new()) {
                    let byte = start + cell.substr_range(glyph.symbol).unwrap().start;
                    let source = byte..byte + glyph.symbol.len();
                    let relative = source.start - at..source.end - at;
                    let value = rich.replacement_at(source.start).unwrap_or(&line[relative]);
                    let style = rich.style_at(byte);
                    for part in Span::raw(value).styled_graphemes(Style::new()) {
                        let span = Span::styled(part.symbol.to_owned(), style);
                        width += span.width();
                        glyphs.push((Some(source.clone()), span));
                    }
                }
                *column = (*column).max(width);
                glyphs
            })
            .collect();
        rows.push((at..end, rendered));
        at = end;
        if row == 0 {
            separator_start = at;
            at += separator.len();
        }
    }

    if columns.iter().sum::<usize>() > available {
        let natural = columns;
        columns = vec![minimum; count];
        let mut spare = available - minimum * count;
        while spare > 0 {
            for (column, &desired) in columns.iter_mut().zip(&natural) {
                if spare == 0 {
                    break;
                }
                if *column < desired {
                    *column += 1;
                    spare -= 1;
                }
            }
        }
    }
    let segments: Vec<_> = columns
        .iter()
        .map(|width| "─".repeat(width + 2 * padding))
        .collect();
    let rule = |left, join, right| {
        vec![(
            None,
            Span::raw(format!("{left}{}{right}", segments.join(join))),
        )]
    };
    let count = rows.len();
    for (index, (source, cells)) in rows.into_iter().enumerate() {
        let mut lines = layout_table_row(cells, &columns, &marks, padding);
        if index == 0 {
            lines.insert(0, rule("┌", "┬", "┐"));
        } else if index + 1 == count {
            lines.push(rule("└", "┴", "┘"));
        } else {
            lines.push(rule("├", "┼", "┤"));
        }
        markup.tables.push(TableRow { source, lines });
        if index == 0 {
            let line = if count == 1 {
                rule("└", "┴", "┘")
            } else {
                rule("├", "┼", "┤")
            };
            markup.tables.push(TableRow {
                source: separator_start..separator_start + separator.len(),
                lines: vec![line],
            });
        }
    }
    markup.links.extend(rich.links);
    Some(data.len())
}

fn layout_table_row(
    cells: Vec<Vec<TableGlyph>>,
    widths: &[usize],
    marks: &[&str],
    padding: usize,
) -> Vec<Vec<TableGlyph>> {
    let mut lines: Vec<Vec<TableGlyph>> = Vec::new();
    for (column, ((cell, &width), mark)) in cells.into_iter().zip(widths).zip(marks).enumerate() {
        let mut rows = vec![(0, Vec::new())];
        for glyph in cell {
            let cells = glyph.1.width();
            let (used, row) = rows.last_mut().unwrap();
            if *used != 0 && *used + cells > width {
                rows.push((cells, vec![glyph]));
            } else {
                *used += cells;
                row.push(glyph);
            }
        }
        let missing = rows.len().saturating_sub(lines.len());
        for _ in 0..missing {
            // 後の列だけが長い場合も、先に描いた列の罫線を続きの行にそろえる。
            let mut blank = Vec::new();
            for &prior in &widths[..column] {
                blank.push((
                    None,
                    Span::raw(format!("│{}", " ".repeat(prior + 2 * padding))),
                ));
            }
            lines.push(blank);
        }
        let mut rows = rows.into_iter();
        for line in &mut lines {
            let (used, glyphs) = rows.next().unwrap_or_default();
            let spare = width.saturating_sub(used);
            let leading = match (mark.starts_with(':'), mark.ends_with(':')) {
                (true, true) => spare / 2,
                (false, true) => spare,
                _ => 0,
            };
            line.push((
                None,
                Span::raw(format!("│{}", " ".repeat(padding + leading))),
            ));
            line.extend(glyphs);
            line.push((None, Span::raw(" ".repeat(padding + spare - leading))));
        }
    }
    for line in &mut lines {
        line.push((None, Span::raw("│")));
    }
    lines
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

fn link_bounds(text: &str) -> Option<(usize, usize)> {
    let close_label = text.strip_prefix('[')?.find("](")? + 1;
    let target = &text[close_label + 2..];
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
    Some((close_label, close_label + 3 + end))
}

pub fn web_link(target: &str) -> bool {
    let Some(rest) = target
        .strip_prefix("https://")
        .or_else(|| target.strip_prefix("http://"))
    else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !host.is_empty()
        && !host.contains('@')
        && !target.contains('\\')
        && !target
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

fn local_target(target: &str) -> bool {
    !target.is_empty()
        && !target.starts_with("//")
        && !target.starts_with('#')
        && !target.contains([':', '\\'])
        && !target.chars().any(char::is_control)
}

fn image_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"]
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
    })
}

fn markdown_target(text: &str) -> Option<(&str, usize)> {
    let prefix = usize::from(text.starts_with('!'));
    let (close, end) = link_bounds(&text[prefix..])?;
    let end = prefix + end;
    let target = text[prefix + close + 2..end - 1].trim();
    let target = target
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(target);
    (web_link(target) || local_target(target)).then_some((target, end))
}

fn bare_target(text: &str, whole_line: bool) -> Option<&str> {
    if text.starts_with("https://") || text.starts_with("http://") {
        let url = text
            .split_whitespace()
            .next()?
            .trim_end_matches(['.', ',', ')', ']', '>', '。', '、']);
        return web_link(url).then_some(url);
    }
    if !whole_line {
        return None;
    }
    let path = text.trim_end();
    let explicit = path.starts_with('/') || path.starts_with("./") || path.starts_with("../");
    let file = path
        .rsplit_once('.')
        .is_some_and(|(_, ext)| !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()));
    (local_target(path) && (explicit || file && !path.contains(char::is_whitespace)))
        .then_some(path)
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
        let candidate = markdown_target(rest)
            .map(|(target, end)| (target, end, true))
            .or_else(|| {
                let boundary = at == 0
                    || text[..at].ends_with(|ch: char| ch.is_whitespace() || "(<[".contains(ch));
                boundary
                    .then(|| bare_target(rest, at == 0 && depth == 0))
                    .flatten()
                    .map(|target| (target, target.len(), false))
            });
        if let Some((target, end, is_markdown)) = candidate {
            let web = web_link(target);
            let path = if web {
                target.split(['?', '#']).next().unwrap()
            } else {
                target
            };
            let name = path.rsplit('/').next().filter(|name| !name.is_empty());
            let image = name.is_some_and(|name| image_extension(name) || web && first == '!');
            if first != '!' || image {
                let source = offset + at..offset + at + end;
                let target = rest.substr_range(target).unwrap();
                markup.links.push(Link {
                    source: source.clone(),
                    target: source.start + target.start..source.start + target.end,
                    image,
                });
                if !is_markdown || image {
                    push(&mut markup.styles, plain..at, base);
                    let style = if image {
                        Style::new().fg(Color::Cyan)
                    } else {
                        Style::new()
                            .fg(Color::Blue)
                            .add_modifier(Modifier::UNDERLINED)
                    };
                    markup.styles.push((source.clone(), base.patch(style)));
                    if let Some(name) = name.filter(|_| image && is_markdown) {
                        let name = rest.substr_range(name).unwrap();
                        markup
                            .replacements
                            .push((source.start..source.start + name.start, "[画像: "));
                        markup
                            .replacements
                            .push((source.start + name.end..source.end, "]"));
                    }
                    at += end;
                    plain = at;
                    continue;
                }
            }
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
            close.map(|(closing, _)| {
                let literal = &tail[..closing];
                let end = count + closing + count;
                if bare_target(literal, true) == Some(literal) {
                    let start = offset + at;
                    let path = if web_link(literal) {
                        literal.split(['?', '#']).next().unwrap()
                    } else {
                        literal
                    };
                    markup.links.push(Link {
                        source: start..start + end,
                        target: start + count..start + count + closing,
                        image: image_extension(path),
                    });
                }
                (count, count + closing, end, CODE, false)
            })
        } else if first == '[' {
            link_bounds(rest).map(|(close, end)| {
                (
                    1,
                    close,
                    end,
                    Style::new()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::UNDERLINED),
                    true,
                )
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
                let links = markup.links.len();
                inline(
                    &rest[open..close],
                    offset + at + open,
                    inner_style,
                    depth + 1,
                    markup,
                );
                if first == '[' {
                    markup.links.truncate(links);
                }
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

    pub fn only_images(mut self) -> Self {
        let within_image = |range: &Range<usize>| {
            self.links.iter().any(|link| {
                link.image && link.source.start <= range.start && range.end <= link.source.end
            })
        };
        self.styles.retain(|(range, _)| within_image(range));
        self.replacements.retain(|(range, _)| within_image(range));
        self
    }

    pub fn table_row(&self, at: usize) -> Option<&TableRow> {
        self.tables
            .get(self.tables.partition_point(|row| row.source.end <= at))
            .filter(|row| row.source.contains(&at))
    }

    fn replacement_at(&self, at: usize) -> Option<&'static str> {
        self.replacements
            .get(
                self.replacements
                    .partition_point(|(range, _)| range.end <= at),
            )
            .filter(|(range, _)| range.contains(&at))
            .map(|(range, replacement)| if range.start == at { *replacement } else { "" })
    }

    // 表示を置換しても、描画する各文字は引用判定に使う元の範囲を保持する。
    pub fn symbol<'a>(&self, source: &'a str, range: &Range<usize>) -> Cow<'a, str> {
        self.replacement_at(range.start)
            .unwrap_or(&source[range.clone()])
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_openable_links_and_keeps_the_original_ranges() {
        let source = "/var/folders/tmp/Screen Shot.png\n配布: [案内](https://example.org/help) [手順](docs/README.md) と https://example.org/a。\n生成: `out/plot.webp`\n![図](https://example.org/image?id=1) [危険](file:///etc/hosts) [秘密](https://user:pw@example.org)";
        let links = markup(source).links;
        assert_eq!(
            links
                .iter()
                .map(|link| (&source[link.target.clone()], link.image))
                .collect::<Vec<_>>(),
            [
                ("/var/folders/tmp/Screen Shot.png", true),
                ("https://example.org/help", false),
                ("docs/README.md", false),
                ("https://example.org/a", false),
                ("out/plot.webp", true),
                ("https://example.org/image?id=1", true),
            ]
        );
        assert_eq!(links[0].source, links[0].target);
        assert_eq!(
            &source[links[1].source.clone()],
            "[案内](https://example.org/help)"
        );
        assert!(!web_link("https://user@host"));
    }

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
