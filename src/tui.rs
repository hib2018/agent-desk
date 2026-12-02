use crate::{Message, Role};
use crossterm::event::Event::Key;
use crossterm::event::KeyEventKind::Release;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use std::io;

pub fn run_demo() -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = demo_loop(&mut terminal);

    ratatui::restore();
    result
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

    loop {
        terminal.draw(|frame| {
            if let Some(index) = opened {
                let body = Paragraph::new(message[index].text.as_str())
                    .block(Block::bordered().title("< Paragraph >"))
                    .wrap(Wrap { trim: false });

                frame.render_widget(body, frame.area());
                return;
            }

            let items = message.iter().map(|message| {
                let speaker = match &message.role {
                    Role::User => "User",
                    Role::Agent => "Agent",
                };
                ListItem::new(format!("{speaker} #`{}\n{}", message.id, message.text))
            });

            let list = List::new(items)
                .block(Block::bordered().title("CHAT  j/k: move  q: close"))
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

            (None, KeyCode::Enter) => opened = selection.selected(),

            (Some(_), KeyCode::Esc) => opened = None,

            _ => {}
        }
    }
}
