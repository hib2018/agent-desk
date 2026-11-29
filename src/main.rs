// src/fx.rs を fx モジュールとして読み込む。
mod fx;

use std::io::{self, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    eprint!("message:\n> ");
    io::stderr().flush()?;

    let mut message = String::new();
    io::stdin().read_line(&mut message)?;
    let message = message.trim_end_matches(['\r', '\n']);

    if message.trim().is_empty() {
        return Ok(());
    }

    fx::prompt_once(message, |event| {
        match event {
            fx::PromptEvent::Text(text) => {
                print!("{text}");
                io::stdout().flush()?;
            }
            fx::PromptEvent::PermissionRequired => {
                eprintln!("\n権限が必要な操作は許可せず中止");
            }
        }
        Ok(())
    })?;

    println!();
    Ok(())
}
