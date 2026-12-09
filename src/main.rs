mod fx;
mod tui;

use std::io::{self, Write};

enum Role {
    User,
    Agent,
}

struct Message {
    id: usize,
    role: Role,
    text: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    match std::env::args().nth(1).as_deref() {
        Some("--demo") => return Ok(tui::run_demo()?),
        Some("--tui") => return tui::run_chat(),
        _ => {}
    }

    let mut session = fx::FxSession::connect()?;

    let result = chat(&mut session);
    let closed = session.close();

    result?;
    closed
}

fn chat(session: &mut fx::FxSession) -> Result<(), Box<dyn std::error::Error>> {
    let mut history: Vec<Message> = Vec::new();

    loop {
        eprint!("User > ");
        io::stderr().flush()?;
        
        let mut message = String::new();
        if io::stdin().read_line(&mut message)? == 0 {
            return Ok(());
        }

        let message = message.trim_end_matches(['\r', '\n']);
        if message.trim().is_empty() {
            continue;
        }

        history.push(Message {
            id: history.len(),
            role: Role::User,
            text: message.to_owned(),
        });

        let mut received_text = false;
        let mut reply = String::new();

        session.prompt(message, |event| {
            match event {
                fx::PromptEvent::Text(text) => {
                    if !received_text {
                        eprintln!("agent(fx) > ");
                        received_text = true;
                    }

                    reply.push_str(text);

                    print!("{text}");
                    io::stdout().flush()?;
                }

                fx::PromptEvent::PermissionRequired => {
                    eprintln!("\n権限が必要な操作");
                }
            }
            Ok(())
        })?;

        if received_text {
            println!();
            history.push(Message {
                id: history.len(),
                role: Role::Agent,
                text: reply,
            });
        }
    }
}
