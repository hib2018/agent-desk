mod fx;

use std::io::{self, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    eprint!("You > ");
    io::stderr().flush()?;

    let mut message = String::new();
    io::stdin().read_line(&mut message)?;
    let message = message.trim_end_matches(['\r', '\n']);

    if message.trim().is_empty() {
        return Ok(());
    }

    let mut received_text = false;

    fx::prompt_once(message, |event| {
        match event {
            fx::PromptEvent::Text(text) => {
                if !received_text {
                    eprintln!("agent(fx) >");
                    received_text = true;
                }

                print!("{text}");
                io::stdout().flush()?;
            }
            fx::PromptEvent::PermissionRequired => {
                eprintln!("\n権限が必要な操作を許可せず、応答を中止");
            }
        }
        Ok(())
    })?;
    
    if received_text {
        println!();
    }

    Ok(())
}
