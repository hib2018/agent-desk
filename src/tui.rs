use crate::{Message, Role};
use crossterm::event::Event::Key;
use crossterm::event::KeyEventKind::Release;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph};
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
            text: "こんにちは。\n何をお手伝いしましょうか？".into(),
        },
        Message {
            id: 1,
            role: Role::Agent,
            text: "こんばんは今日は１２月２日です".into(),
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
            body_width = (usize::from(area.width) * 2).div_ceil(3).max(1);

            if let Some(index) = opened {
                let entry = &message[index];
                let alignment = match &entry.role {
                    Role::User => Alignment::Right,
                    Role::Agent => Alignment::Left,
                };

                let wrapped = wrap_lines(&entry.text, body_width);
                cursor.clamp(&wrapped);

                let visible_rows = usize::from(area.height.saturating_sub(1));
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

                let body = Paragraph::new(Text::from(lines).alignment(alignment))
                    .block(Block::default().title("< Paragraph >"));

                frame.render_widget(body, area);
                return;
            }

            let items = message.iter().map(|entry| {
                let (speaker, alignment) = match &entry.role {
                    Role::User => ("User", Alignment::Right),
                    Role::Agent => ("Agent", Alignment::Left),
                };

                let mut lines = vec![Line::raw(format!("{speaker} #{}", entry.id))];

                let preview_rows = usize::from(area.height.saturating_sub(2));
                lines.extend(
                    wrap_lines(&entry.text, body_width)
                        .into_iter()
                        .take(preview_rows)
                        .map(Line::raw),
                );

                ListItem::new(Text::from(lines).alignment(alignment))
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
