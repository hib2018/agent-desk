use crate::rex_edit::{Scratch, program_path};
use crate::{Message, Role};
use std::fs;
use std::io;
use std::process::Command;

pub enum Document {
    CodeDiff,
    Turn(String),
}

pub struct Preview {
    _scratch: Scratch,
    pub command: Command,
    pub title: &'static str,
}

impl Preview {
    pub fn prepare(document: Document) -> io::Result<Self> {
        let path = program_path("leaf")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "PATH に leaf がありません"))?;
        let (title, name, bytes) = match document {
            Document::CodeDiff => (
                "Leaf · Code diff: HEAD → worktree",
                "changes.patch",
                code_diff()?,
            ),
            Document::Turn(text) => ("Leaf · Agent response", "response.md", text.into_bytes()),
        };
        let scratch = Scratch::new("leaf")?;
        let file = scratch.0.join(name);
        fs::write(&file, bytes)?;
        let mut command = Command::new(path);
        if name == "changes.patch" {
            command.args(["diff", "--patch"]);
        } else {
            command.arg("open");
        }
        command.arg(file);
        Ok(Self {
            _scratch: scratch,
            command,
            title,
        })
    }
}

fn code_diff() -> io::Result<Vec<u8>> {
    let root = crate::ael::git_root(&std::env::current_dir()?)?;
    let (status, patch, stderr) = crate::ael::run(Command::new("git").current_dir(root).args([
        "--no-pager",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-relative",
        "HEAD",
        "--",
    ]))?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "git diff: {}",
            crate::backend::terminal_text(String::from_utf8_lossy(&stderr).trim())
        )));
    }
    if patch.is_empty() {
        return Err(io::Error::other(
            "追跡対象のコード差分はありません（未追跡ファイルは対象外です）",
        ));
    }
    Ok(patch)
}

pub fn turn_text(
    messages: &[Message],
    selected: usize,
    active_turn: Option<usize>,
) -> io::Result<String> {
    let end = messages
        .get(selected..)
        .and_then(|items| items.get(1..))
        .ok_or_else(|| io::Error::other("発言を選んでください"))?;
    let end = selected
        + 1
        + end
            .iter()
            .take_while(|item| item.role != Role::User)
            .count();
    let Some(start) = messages[..=selected]
        .iter()
        .rposition(|item| item.role == Role::User)
    else {
        // 再生時に対応するユーザー発言がなければ、別の応答を同じターンと推測しない。
        return nonempty(messages[selected].text.clone());
    };
    if active_turn == Some(start) {
        return Err(io::Error::other("応答が終わってから Leaf で開いてください"));
    }
    nonempty(
        messages[start + 1..end]
            .iter()
            .filter(|item| !item.text.trim().is_empty())
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}

fn nonempty(text: String) -> io::Result<String> {
    if text.trim().is_empty() {
        Err(io::Error::other("このターンに開ける応答本文はありません"))
    } else {
        Ok(text)
    }
}

#[test]
fn selected_turn_keeps_only_its_agent_markdown() {
    let messages: Vec<_> = [
        (Role::Agent, "復元済み"),
        (Role::User, "秘密の依頼"),
        (Role::Agent, "# 見出し"),
        (Role::Agent, "```rust\nlet x = 1;\n```"),
        (Role::User, "次の依頼"),
        (Role::Agent, "混ぜない"),
    ]
    .into_iter()
    .enumerate()
    .map(|(id, (role, text))| Message {
        id,
        role,
        text: text.into(),
        attachments: Vec::new(),
    })
    .collect();
    let expected = "# 見出し\n\n```rust\nlet x = 1;\n```";
    assert_eq!(turn_text(&messages, 1, Some(4)).unwrap(), expected);
    assert_eq!(turn_text(&messages, 3, None).unwrap(), expected);
    assert_eq!(turn_text(&messages, 0, None).unwrap(), "復元済み");
    assert!(turn_text(&messages, 1, Some(1)).is_err());
    assert!(turn_text(&messages[..2], 1, None).is_err());
}
