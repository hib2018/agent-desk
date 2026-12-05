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
    fn move_by_key  (&mut self, text: &str, key: char) {
        let lines: Vec<_> = text.split('\n').collect();

        match key {
            'h' => self.col = self.col.saturating_sub(1),
            'l' => self.col += 1,
            'j' => self.row = (self.row + 1).min(lines.len() - 1),
            'k' => self.row = self.row.saturating_sub(1),
            _ => return,
        }

        let width = Span::raw(lines[self.row])
            .styled_graphemes(Style::default())
            .count();
        self.col = self.col.min(width.saturating_sub(1));
    }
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

    loop {
        terminal.draw(|frame| {
            if let Some(index) = opened {
                let highlight = Style::default().add_modifier(Modifier::REVERSED);

                let lines: Vec<_> = message[index]
                    .text
                    .split('\n')
                    .enumerate()
                    .map(|(row, text)| {
                        if row != cursor.row {
                            return Line::raw(text);
                        }

                        if text.is_empty() {
                            return Line::from(Span::styled(" ", highlight));
                        }

                        let spans: Vec<_> = Span::raw(text)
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

                let body = Paragraph::new(lines)
                    .block(Block::default().title("< Paragraph >"));

                frame.render_widget(body, frame.area());
                return;
            }
            
            let items = message.iter().map(|message| {
                let (speaker, alignment) = match &message.role {
                    Role::User => ("User", Alignment::Right),
                    Role::Agent => ("Agent", Alignment::Left),
                };

                let text = Text::from(format!("{speaker} #{}\n{}", message.id, message.text))
                    .alignment(alignment);

                ListItem::new(text)
            });
            
            let list = List::new(items)
                .block(Block::default().title("< AGENT-DESK >"))
                .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

            frame.render_stateful_widget(list, frame.area(), &mut selection);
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
                cursor.move_by_key(&message[index].text, key);
            }

            (Some(_), KeyCode::Esc) => opened = None,

            _ => {}
        }
    }
}
