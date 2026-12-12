use crate::fx::{FileDiff, terminal_text};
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

pub struct SkillCandidate {
    pub name: String,
    pub source: String,
    pub description: String,
    pub ambiguous: bool,
}

pub fn skill_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')
}

pub fn skill_candidates() -> io::Result<Vec<SkillCandidate>> {
    let cwd = std::env::current_dir()?.canonicalize()?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|p| p.canonicalize().ok());
    let fx_home = std::env::var_os("FX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.as_ref().map(|p| p.join(".fx")));
    Ok(discover_skills(&cwd, home.as_deref(), fx_home.as_deref()))
}

fn discover_skills(cwd: &Path, home: Option<&Path>, fx_home: Option<&Path>) -> Vec<SkillCandidate> {
    const PROJECT: &[&str] = &[
        ".fx/skills",
        "skills",
        ".opencode/skills",
        ".codex/skills",
        ".claude/skills",
        ".agents/skills",
        ".claw/skills",
    ];
    const PERSONAL: &[&str] = &[
        ".config/opencode/skills",
        ".codex/skills",
        ".claude/skills",
        ".agents/skills",
        ".claw/skills",
    ];
    let mut candidates = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut scan = |root: PathBuf, source: &str, owner: Option<&Path>| {
        let Ok(canonical_root) = root.canonicalize() else {
            return;
        };
        if owner.is_some_and(|owner| !canonical_root.starts_with(owner))
            || owner.is_none() && root.symlink_metadata().is_ok_and(|meta| meta.is_symlink())
        {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&canonical_root) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let Ok(directory) = entry.path().canonicalize() else {
                continue;
            };
            // 互換ルートのリンクは、fx が既定で許容する範囲だけを候補にする。
            if !kind.is_dir()
                && !(kind.is_symlink() && owner.is_some_and(|owner| directory.starts_with(owner)))
            {
                continue;
            }
            let file = directory.join("SKILL.md");
            if !file.symlink_metadata().is_ok_and(|meta| meta.is_file())
                || !seen.insert(file.clone())
            {
                continue;
            }
            let Some(fallback) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some((name, description)) = skill_metadata(&file, &fallback) else {
                continue;
            };
            candidates.push(SkillCandidate {
                name,
                source: source.to_owned(),
                description,
                ambiguous: false,
            });
        }
    };
    for path in cwd.ancestors().take_while(|path| Some(*path) != home) {
        for root in PROJECT {
            scan(path.join(root), &format!("project · {root}"), Some(path));
        }
    }
    if let Some(path) = fx_home {
        scan(path.join("skills"), "fx · 個人", None);
    }
    if let Some(path) = home {
        for root in PERSONAL {
            scan(path.join(root), &format!("個人 · {root}"), Some(path));
        }
    }
    candidates.sort_by_key(|item| (item.name.to_ascii_lowercase(), item.source.clone()));
    let mut counts = std::collections::HashMap::new();
    for skill in &candidates {
        *counts.entry(skill.name.to_ascii_lowercase()).or_insert(0) += 1;
    }
    for skill in &mut candidates {
        skill.ambiguous = counts[&skill.name.to_ascii_lowercase()] > 1;
    }
    candidates
}

fn skill_metadata(path: &Path, fallback: &str) -> Option<(String, String)> {
    let mut head = Vec::new();
    File::open(path)
        .ok()?
        .take(16 * 1024)
        .read_to_end(&mut head)
        .ok()?;
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    let (name, description) = if lines.next().is_some_and(|line| line.trim() == "---") {
        let mut name = None;
        let mut description = "";
        let mut closed = false;
        for line in lines {
            if line.trim() == "---" {
                closed = true;
                break;
            }
            if let Some((field, value)) = line.split_once(':') {
                let value = value.trim();
                let unquote = |quote| {
                    value
                        .strip_prefix(quote)
                        .and_then(|s| s.strip_suffix(quote))
                };
                let value = unquote('"').or_else(|| unquote('\'')).unwrap_or(value);
                match field {
                    "name" => name = Some(value),
                    "description" if !value.starts_with(['|', '>']) => description = value,
                    _ => {}
                }
            }
        }
        if !closed {
            return None;
        }
        (name?, description)
    } else {
        (fallback, "")
    };
    if name.is_empty() || name.len() > 64 || !name.chars().all(skill_name_char) {
        return None;
    }
    Some((
        name.to_owned(),
        terminal_text(&description.chars().take(100).collect::<String>()),
    ))
}

#[test]
fn skill_candidates_include_fx_and_project_without_ambiguous_selection() {
    let temp = std::env::temp_dir().join(format!(
        "agent-desk-skills-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let home = temp.join("home");
    let cwd = home.join("project");
    let fx = temp.join("profile");
    for (root, folder, text) in [
        (
            fx.join("skills"),
            "personal",
            "---\nname: task\ndescription: Run checks\n---\nbody",
        ),
        (cwd.join(".fx/skills"), "task", "# Project task"),
        (home.join(".codex/skills"), "other", "# Other"),
        (
            cwd.join("skills"),
            "broken",
            "---\ndescription: no name\n---",
        ),
    ] {
        let folder = root.join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), text).unwrap();
    }
    let found = discover_skills(
        &cwd.canonicalize().unwrap(),
        Some(&home.canonicalize().unwrap()),
        Some(&fx),
    );
    std::fs::remove_dir_all(temp).unwrap();
    assert_eq!(
        found
            .iter()
            .map(|s| (s.name.as_str(), s.ambiguous))
            .collect::<Vec<_>>(),
        [("other", false), ("task", true), ("task", true)]
    );
    assert!(
        found
            .iter()
            .any(|s| s.source == "fx · 個人" && s.description == "Run checks")
    );
}

pub fn skill_diagnostics() -> io::Result<String> {
    let output = Command::new("fx")
        .args(["doctor", "skills", "--json"])
        .output()?;
    format_skill_diagnostics(&output.stdout).map_err(|err| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.trim().is_empty() {
            err
        } else {
            io::Error::other(terminal_text(stderr.trim()))
        }
    })
}

fn format_skill_diagnostics(output: &[u8]) -> io::Result<String> {
    let report: serde_json::Value = serde_json::from_slice(output)?;
    let checks = report["checks"]
        .as_array()
        .filter(|_| report["kind"] == "doctor")
        .ok_or_else(|| io::Error::other("fx doctor の応答が不正です"))?;
    let mut issues = Vec::new();
    for check in checks {
        if check["area"] != "skills" || check["status"] == "ok" {
            continue;
        }
        let Some(detail) = check["detail"].as_str() else {
            continue;
        };
        let detail = terminal_text(detail);
        issues.push(if let Some(fix) = check["fix"].as_str() {
            format!("{detail}\n  対処: {}", terminal_text(fix))
        } else {
            detail
        });
    }
    Ok(if issues.is_empty() {
        "スキルの読み込み警告はありません。".into()
    } else {
        issues.join("\n\n")
    })
}

#[test]
fn skill_doctor_formats_only_skill_issues() {
    let report = serde_json::json!({"kind": "doctor", "checks": [
        {"area": "skills", "status": "ok", "detail": "healthy"},
        {"area": "skills", "status": "warn", "detail": "bad\nlink", "fix": "repair"},
        {"area": "auth", "status": "fail", "detail": "unrelated"},
    ]});
    assert_eq!(
        format_skill_diagnostics(report.to_string().as_bytes()).unwrap(),
        "bad\\nlink\n  対処: repair"
    );
    assert!(format_skill_diagnostics(b"not json").is_err());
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

pub fn preview_image(path: &Path, pasted_by_user: bool) -> io::Result<()> {
    let path = if pasted_by_user && path.is_absolute() {
        let path = path.canonicalize()?;
        if !path.is_file() {
            return Err(io::Error::other("画像ファイルを指定してください"));
        }
        path
    } else {
        local_file(path)?
    };
    let mut signature = [0; 12];
    File::open(&path)?.read_exact(&mut signature)?;
    if !is_image_signature(&signature) {
        return Err(io::Error::other("対応する画像ファイルではありません"));
    }
    system_open(path.as_os_str(), true)
}

fn is_image_signature(bytes: &[u8; 12]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.starts_with(b"RIFF") && &bytes[8..] == b"WEBP")
        || bytes.starts_with(b"BM")
        || bytes.starts_with(b"II*\0")
        || bytes.starts_with(b"MM\0*")
}

pub fn open_web_link(url: &str) -> io::Result<()> {
    if !crate::markdown::web_link(url) {
        return Err(io::Error::other("HTTP(S) のリンクだけを開けます"));
    }
    system_open(std::ffi::OsStr::new(url), false)
}

fn system_open(target: &std::ffi::OsStr, image: bool) -> io::Result<()> {
    if !cfg!(target_os = "macos") {
        return Err(io::Error::other(
            "システムビューアーは macOS のみ対応しています",
        ));
    }
    let mut command = Command::new("/usr/bin/open");
    if image {
        command.args(["-a", "Preview"]);
    }
    let status = command
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("リンクを開けません: {status}")))
    }
}

#[test]
fn image_preview_checks_file_signatures() {
    assert!(is_image_signature(b"\x89PNG\r\n\x1a\n1234"));
    assert!(is_image_signature(b"RIFF1234WEBP"));
    assert!(!is_image_signature(b"#!/bin/sh   "));
    assert!(open_web_link("file:///tmp/example.png").is_err());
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
