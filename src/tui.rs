use crate::{Message, Role};
use crossterm::event::Event::Key;
use crossterm::event::KeyEventKind::Release;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::style::{Modifier, Style};
use ratatui::symbols::block;
use ratatui::widgets::{Block, List, ListItem, ListState, Padding, Paragraph};
use ratatui::text::{Line, Span, Text};
use ratatui::layout::Alignment;
use serde_json::value::Index;
use std::io;

pub fn run_demo() -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = demo_loop(&mut terminal);

    ratatui::restore();
    result
}

#[derive(Default)]
struct BodyCursor {
    row: usize,
    col: usize,
}

fn place_message<'a>(
    mut lines: Vec<Line<'a>>,
    role: &Role,
    area_width: u16,
    block_width: usize,
) -> Text<'a> {
    match role {
        Role::Agent => {
            let rule = "─".repeat(usize::from(area_width).div_ceil(4).saturating_sub(1));

            for line in &mut lines {
                line.spans.insert(0, Span::raw("│ "));
            }

            lines.insert(0, Line::raw(format!("╭{rule}")));
            lines.push(Line::raw(format!("╰{rule}")));
        }
        
        Role::User => {
            let padding = " ".repeat(usize::from(area_width).saturating_sub(block_width + 2));
            let prefix = format!("{padding}▌ ");

            for line in &mut lines {
                line.spans.insert(0, Span::raw(prefix.clone()));
            }
        }
    }

    Text::from(lines).alignment(Alignment::Left)
}

impl BodyCursor {
    fn clamp(&mut self, lines: &[String]) {
        self.row = self.row.min(lines.len() - 1);

        let columns = Span::raw(lines[self.row].as_str())
                .styled_graphemes(Style::default())
                .count();
        self.col = self.col.min(columns.saturating_sub(1));
    }

    fn move_by_key(&mut self, lines: &[String], key: char) {
        match key {
            'h' => self.col = self.col.saturating_sub(1),
            'l' => self.col += 1,
            'j' => self.row += 1,
            'k' => self.row = self.row.saturating_sub(1),
            _ => return,
        }

        self.clamp(lines);
    }
}

fn wrap_lines(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();

    for source in text.split('\n') {
        let span = Span::raw(source);
        let mut line = String::new();
        let mut used = 0;

        for grapheme in span.styled_graphemes(Style::default()) {
            let cells =  Span::raw(grapheme.symbol).width();
            if !line.is_empty() && used + cells > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            
            line.push_str(grapheme.symbol);
            used += cells;
        }

        lines.push(line);
    }

    lines
}

fn demo_loop(terminal: &mut ratatui::DefaultTerminal) -> io::Result<()> {
    let message = [
        Message {
            id: 0,
            role: Role::User,
            text: "会話の表示を試したい。".into(),
        },
        Message {
            id: 1,
            role: Role::Agent,
            text: "まずは短い発言で、左右の配置を確認しましょう。".into(),
        },
        Message {
            id: 2,
            role: Role::User,
            text: "次は狭い端末でも試したいので、改行を入れない長い発言を用意してください。画面の右端でどこまで見えるのか、発言を開いたときに続きへ移動できるのか、端末の幅を変えるとどう見え方が変わるのかを確認したいです。".into(),
        },
        Message {
            id: 3,
            role: Role::Agent,
            text: "まず、この長い発言を選んで開いてみてください。\n\n短い行。\n次は少し長い行です。短い行と長い行を上下に移動すると、カーソルの列がどう変わるかを確認できます。\n最後の行には日本語と英語を混ぜます：東京 / Tokyo / １２３ / abc".into(),
        },
        Message {
            id: 4,
            role: Role::User,
            text: "コードが含まれる返答も見たい。\nRustの短い例を出して。".into(),
        },
        Message {
            id: 5,
            role: Role::Agent,
            text: r#"### Rust の例

次のコードは、発言を順番に表示します。

```rust
let messages = ["こんにちは", "また明日"];
for (index, message) in messages.iter().enumerate() {
    println!("{index}: {message}");
}
```

- 空行を挟んだときの見え方
- コードの字下げが崩れないか
- 短い行から長い行に移動したときのカーソル位置"#.into(),
        },
        Message {
            id: 6,
            role: Role::User,
            text: "最後に、日本語と絵文字が混ざった行でカーソルを動かしたい。".into(),
        },
        Message {
            id: 7,
            role: Role::Agent,
            text: "日本語：こんにちは、世界。\n絵文字：猫🐈と犬🐕、開発者👩‍💻、旗🇯🇵。\n結合文字：cafe\u{301} と café は似て見えます。\n\n以上です。".into(),
        },
    ];

    let mut selection = ListState::default();
    selection.select(Some(0));

    let mut opened: Option<usize> = None;

    let mut cursor = BodyCursor::default();

    let mut body_width = 1;

    loop {
        terminal.draw(|frame| {
            let area = frame.area();
            body_width = (usize::from(area.width) * 2)
                .div_ceil(3)
                .saturating_sub(2)
                .max(1);

            if let Some(index) = opened {
                let entry = &message[index];
                
                let wrapped = wrap_lines(&entry.text, body_width);
                cursor.clamp(&wrapped);
                
                let reserved_rows = match &entry.role {
                    Role::Agent => 3,
                    Role:: User => 1,
                };
                let visible_rows = usize::from(area.height.saturating_sub(reserved_rows));
                let first_row = cursor.row.saturating_sub(visible_rows.saturating_sub(1));
                let highlight = Style::default().add_modifier(Modifier::REVERSED);

                let lines: Vec<_> = wrapped
                    .iter()
                    .enumerate()
                    .skip(first_row)
                    .take(visible_rows)
                    .map(|(row, text)| {
                        if row != cursor.row {
                            return Line::raw(text.as_str());
                        }

                        if text.is_empty() {
                            return Line::from(Span::styled(".", highlight));
                        }

                        let spans: Vec<_> = Span::raw(text.as_str())
                            .styled_graphemes(Style::default())
                            .enumerate()
                            .map(|(col, grapheme)| {
                                let symbol = grapheme.symbol.to_owned();
                                if col == cursor.col {
                                    Span::styled(symbol, highlight)
                                } else {
                                    Span::raw(symbol)
                                }
                            })
                            .collect();

                        Line::from(spans)
                    })
                    .collect();

                let block_width = wrapped
                    .iter()
                    .map(|line| Span::raw(line.as_str()).width())
                    .max()
                    .unwrap_or(0)
                    .max(1);
                    
                let body = Paragraph::new(place_message(lines, &entry.role, area.width, block_width))
                    .block(Block::default().title("< Paragraph >"));

                frame.render_widget(body, area);
                return;
            }
            
            let items = message.iter().enumerate().map(|(index, entry)| {
                let has_next = index + 1 < message.len();
                let gap_rows = if has_next { 1 } else { 0 };

                let reserved_rows = match &entry.role {
                    Role::Agent => 3,
                    Role::User => 1,
                };

                let preview_row = usize::from(
                    area.height.saturating_sub(reserved_rows + gap_rows),
                );

                let lines: Vec<_> = wrap_lines(&entry.text, body_width)
                    .into_iter()
                    .take(preview_row)
                    .map(Line::raw)
                    .collect();

                let block_width = lines
                    .iter()
                    .map(Line::width)
                    .max()
                    .unwrap_or(0)
                    .max(1);

                let mut text = place_message(lines, &entry.role, area.width, block_width);

                if has_next {
                    text.lines.push(Line::raw(""));
                }

                ListItem::new(text)
            }); 
                        
            let list = List::new(items)
                .block(Block::default().title("< AGENT-DESK >"))
                .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

            frame.render_stateful_widget(list, area, &mut selection);
        })?;
        
        let Event::Key(key) = event::read()? else {
            continue;
        };
        
        if key.kind == KeyEventKind::Release {
            continue;
        }

        let index = selection.selected().unwrap_or(0);

        match (opened, key.code) {
            (_, KeyCode::Char('q')) => return Ok(()),

            (None, KeyCode::Char('j')) => {
                selection.select(Some((index + 1).min(message.len() - 1)));
            }

            (None, KeyCode::Char('k')) => {
                selection.select(Some(index.saturating_sub(1)));
            }

            (None, KeyCode::Enter) => {
                opened = selection.selected();
                cursor = BodyCursor::default();
            }

            (Some(index), KeyCode::Char(key @ ('h' | 'j' | 'k' | 'l'))) => {
                let lines = wrap_lines(&message[index].text, body_width);
                cursor.move_by_key(&lines, key);
            }

            (Some(_), KeyCode::Esc) => opened = None,

            _ => {}
        }
    }
}
