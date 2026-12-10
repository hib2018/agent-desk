use crate::fx::FileDiff;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const NOTE_PATH: &str = ".agent-desk-note.md";

pub fn read_note() -> io::Result<String> {
    let path = Path::new(NOTE_PATH);
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(io::Error::other("通常のファイルではありません")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(err) => return Err(err),
    }
    let mut text = String::new();
    File::open(path)?
        .take(65_537)
        .read_to_string(&mut text)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::InvalidData {
                io::Error::other("Note は UTF-8 のテキストにしてください（表示上限 64 KiB）")
            } else {
                err
            }
        })?;
    if text.len() > 65_536 {
        return Err(io::Error::other("Note の表示上限は 64 KiB です"));
    }
    Ok(text)
}

pub fn git_status() -> io::Result<String> {
    let output = Command::new("git")
        .args([
            "--no-optional-locks",
            "status",
            "--short",
            "--branch",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn code_location(text: &str) -> Option<(&str, u32, u32)> {
    let (left, last) = text.split_once(':')?;
    let (line, column) = last.split_once(':').unwrap_or((last, "1"));
    let path = Path::new(left);
    let positive = |n: &str| n.parse::<u32>().ok().filter(|n| *n != 0);
    if path.extension().is_none() || left.chars().any(|ch| ch.is_control()) {
        return None;
    }
    Some((left, positive(line)?, positive(column)?))
}

pub fn local_file(path: &Path) -> io::Result<PathBuf> {
    let root = std::env::current_dir()?.canonicalize()?;
    let path = root.join(path).canonicalize()?;
    if path.starts_with(root) && path.is_file() {
        Ok(path)
    } else {
        Err(io::Error::other(
            "作業ディレクトリ内のファイルだけを開けます",
        ))
    }
}

#[test]
fn parses_explicit_code_location_without_accepting_commands() {
    assert_eq!(code_location("src/tui.rs:10"), Some(("src/tui.rs", 10, 1)));
    assert_eq!(
        code_location("src/path with spaces.rs:4:7"),
        Some(("src/path with spaces.rs", 4, 7))
    );
    assert_eq!(code_location("src/tui.rs:0"), None);
    assert_eq!(code_location("src/tui.rs:10|quit"), None);
}

// 変更前後の共通する冒頭・末尾を除き、通知単位の変更部分を比較する。
pub fn diff_excerpt(diff: &FileDiff) -> String {
    let before: Vec<_> = diff
        .before
        .as_deref()
        .unwrap_or("")
        .split_inclusive('\n')
        .collect();
    let after: Vec<_> = diff.after.split_inclusive('\n').collect();
    let prefix = before
        .iter()
        .zip(&after)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mut body = format!("{} · {}行目\n", diff.path, prefix + 1);
    for (marker, lines) in [
        ('-', &before[prefix..before.len() - suffix]),
        ('+', &after[prefix..after.len() - suffix]),
    ] {
        for line in lines.iter().take(40) {
            body.push(marker);
            body.push_str(
                &line
                    .trim_end_matches('\n')
                    .chars()
                    .take(240)
                    .collect::<String>(),
            );
            if line.trim_end_matches('\n').chars().count() > 240 {
                body.push('…');
            }
            body.push('\n');
        }
        if lines.len() > 40 {
            body.push_str("… 残りの行は省略\n");
        }
    }
    body
}

#[test]
fn compares_only_the_changed_span() {
    let diff = FileDiff {
        path: "a.rs".into(),
        before: Some("head\nold\ntail\n".into()),
        after: "head\nnew\ntail\n".into(),
    };
    assert_eq!(diff_excerpt(&diff), "a.rs · 2行目\n-old\n+new\n");
}
