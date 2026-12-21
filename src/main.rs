mod ael;
mod agent_diff;
mod agents;
mod attachment;
mod backend;
mod chat;
mod codex;
mod fcom;
mod fx;
#[cfg(all(feature = "gui", target_os = "macos"))]
mod gui;
mod leaf;
mod markdown;
mod pi;
mod prop_review;
mod rex_edit;
mod sakana;
mod session;
mod tasks;
mod tui;
mod worker;
mod workflow;
mod workspace;
mod worktrees;

use std::io::{self, IsTerminal, Write};

#[derive(PartialEq, Eq)]
enum Role {
    User,
    Agent,
}

struct Message {
    id: usize,
    role: Role,
    text: String,
    attachments: Vec<attachment::Attachment>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--agent-worker") => {
            let label = args.next().ok_or("Provider が必要です")?;
            let provider = backend::Provider::ALL.iter().copied()
                .find(|p| p.label().eq_ignore_ascii_case(&label)).ok_or("不明な Provider")?;
            let target = args.next().filter(|v| !v.is_empty());
            let model = args.next().filter(|v| !v.is_empty());
            return worker::run(provider, target, model);
        }
        Some("--gui") => {
            let _live = match (args.next().as_deref(), args.next()) {
                (None, None) => false,
                (Some("--fx"), None) => true,
                _ => return Err("使い方: agent-desk --gui [--fx]".into()),
            };
            #[cfg(all(feature = "gui", target_os = "macos"))]
            return gui::run(_live);
            #[cfg(not(all(feature = "gui", target_os = "macos")))]
            return Err("GUI は macOS で cargo run --features gui -- --gui を使用してください".into());
        }
        Some("--demo") => return Ok(tui::run_demo()?),
        Some("--tui") => {
            let target = match (args.next(), args.next(), args.next()) {
                (None, None, None) => None,
                (Some(flag), Some(id), None) if flag == "--session" && !id.is_empty() => Some(id),
                _ => return Err("使い方: agent-desk --tui [--session ID]".into()),
            };
            return tui::run_chat(target);
        }
        _ => {}
    }

    let (mut session, _) = backend::connect(None, None, None)?;

    let result = chat(session.as_mut());
    let closed = session.close();

    result?;
    closed
}

fn chat(session: &mut dyn backend::AgentBackend) -> Result<(), Box<dyn std::error::Error>> {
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
            attachments: Vec::new(),
            id: history.len(),
            role: Role::User,
            text: message.to_owned(),
        });

        let mut received_text = false;
        let mut reply = String::new();

        let _lease = agents::lease(&std::env::current_dir()?, backend::Provider::Fx)?;
        session.prompt(
            message,
            Vec::new(),
            &mut |event| {
                let backend::PromptEvent::Text(text) = event else {
                    return Ok(());
                };
                if !received_text {
                    eprintln!("agent(fx) > ");
                    received_text = true;
                }
                reply.push_str(text);
                print!("{text}");
                io::stdout().flush()
            },
            &mut confirm_permission,
        )?;

        if received_text {
            println!();
            history.push(Message {
                attachments: Vec::new(),
                id: history.len(),
                role: Role::Agent,
                text: reply,
            });
        }
    }
}

fn confirm_permission(request: &backend::PermissionRequest) -> io::Result<Option<usize>> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        eprintln!("権限確認には端末が必要です。ターンを中止します。");
        return Ok(None);
    }

    eprintln!("\n[権限確認]\n{}", request.display());
    loop {
        eprint!("選択肢の番号を入力（空行でターン中止）> ");
        io::stderr().flush()?;
        let mut input = String::new();
        if io::stdin().read_line(&mut input)? == 0 || input.trim().is_empty() {
            return Ok(None);
        }
        if let Some(index) = request.choice(&input) {
            return Ok(Some(index));
        }
        eprintln!("表示されている番号を入力してください。");
    }
}
