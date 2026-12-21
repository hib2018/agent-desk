use crate::{ael, backend::terminal_text};
use std::path::{Path, PathBuf};
use std::process::Command;

const TREE_LIMIT: usize = 16;
const DIFF_LIMIT: usize = 32 * 1024;

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    // 呼び出し元の GIT_DIR 等で別のリポジトリに書き込まない。
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
            "-c",
            "protocol.allow=never",
        ])
        .args(args);
    let (status, out, err) = ael::run(&mut cmd).map_err(|e| e.to_string())?;
    if !status.success() {
        let detail: String = String::from_utf8_lossy(&err)
            .trim()
            .chars()
            .take(300)
            .collect();
        return Err(format!(
            "git {} ({status}): {}",
            args[0],
            terminal_text(&detail)
        ));
    }
    String::from_utf8(out).map_err(|_| "Git の出力を UTF-8 として読めません".into())
}

pub(crate) fn root(cwd: &Path) -> Result<PathBuf, String> {
    let path = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let path = path.strip_suffix('\n').unwrap_or(&path);
    let here = cwd.canonicalize().map_err(|e| e.to_string())?;
    if terminal_text(path) != path || !Path::new(path).is_absolute() || !here.starts_with(path) {
        return Err("作業ディレクトリが不正です".into());
    }
    Ok(path.into())
}

// status や checkout でも .gitattributes を通じて外部コマンドが実行され得る。
fn check_filters(cwd: &Path) -> Result<(), String> {
    let keys = git(cwd, &["config", "--null", "--name-only", "--list"])?;
    if keys.split('\0').any(|key| {
        key.starts_with("filter.")
            && matches!(key.rsplit('.').next(), Some("process" | "clean" | "smudge"))
    }) {
        return Err("外部フィルター設定があるため実行できません".into());
    }
    Ok(())
}

pub(crate) fn changes(path: &Path) -> Result<String, String> {
    if root(path)? != path {
        return Err("作業ディレクトリが一致しません".into());
    }
    check_filters(path)?;
    git(
        path,
        &[
            "status",
            "--porcelain=v1",
            "--no-renames",
            "--ignore-submodules=all",
            "--untracked-files=normal",
        ],
    )
}

fn status(path: &Path) -> Result<String, String> {
    let changes = changes(path)?;
    if changes.is_empty() {
        return Ok("clean".into());
    }
    let untracked = changes
        .lines()
        .filter(|line| line.starts_with("?? "))
        .count();
    Ok(format!(
        "変更 {} · 未追跡 {untracked}",
        changes.lines().count() - untracked
    ))
}

pub fn inspect(cwd: &Path) -> Result<String, String> {
    let selected = root(cwd)?;
    let list = git(&selected, &["worktree", "list", "--porcelain", "-z"])?;
    let mut text = String::from("Git worktree · * 選択中（サブモジュール除外）\n");
    let mut omitted = false;
    for (count, entry) in list.split("\0\0").filter(|s| !s.is_empty()).enumerate() {
        let mut fields = entry.split('\0');
        let name = fields
            .next()
            .and_then(|s| s.strip_prefix("worktree "))
            .ok_or("worktree 一覧が不正です")?;
        let path = Path::new(name);
        let current = path == selected;
        if count >= TREE_LIMIT && !current {
            if !omitted {
                omitted = true;
                text.push_str("… 一覧を省略\n");
            }
            continue;
        }
        let mut branch = "detached HEAD";
        let mut flags = String::new();
        let mut unavailable = false;
        for field in fields {
            if let Some(value) = field.strip_prefix("branch refs/heads/") {
                branch = value;
            }
            match field.split(' ').next() {
                Some("bare") => {
                    branch = "bare";
                    unavailable = true
                }
                Some("locked") => flags.push_str(" locked"),
                Some("prunable") => {
                    flags.push_str(" prunable");
                    unavailable = true
                }
                _ => {}
            }
        }
        let state = if unavailable {
            "対象外".into()
        } else {
            status(path).unwrap_or_else(|_| "状態取得不能".into())
        };
        let mark = if current { '*' } else { ' ' };
        let row = terminal_text(&format!("{mark} {branch}{flags} · {state} · {name}"));
        text.extend(row.chars().take(512));
        if row.chars().count() > 512 {
            text.push('…');
        }
        text.push('\n');
    }
    text.push_str("\n選択中の差分 · HEAD → 作業ツリー（未追跡は除外）\n");
    let patch = check_filters(&selected).and_then(|_| {
        git(
            &selected,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "--ignore-submodules=all",
                "HEAD",
                "--",
            ],
        )
    });
    match patch {
        Err(err) => text.push_str(&format!("比較不能: {err}")),
        Ok(diff) if diff.is_empty() => text.push_str("変更なし"),
        Ok(diff) => {
            let start = text.len();
            for (i, line) in diff.lines().enumerate() {
                let safe = terminal_text(line);
                if i >= 400 || text.len() - start + safe.len() + 1 > DIFF_LIMIT {
                    text.push_str("… 差分を省略\n");
                    break;
                }
                text.push_str(&safe);
                text.push('\n');
            }
        }
    }
    Ok(text)
}

pub fn create(cwd: &Path, branch: &str, path: &Path) -> Result<String, String> {
    let selected = root(cwd)?;
    let parent = selected.parent().ok_or("親ディレクトリがありません")?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("作成先が不正です")?;
    let target = parent.join(name);
    let absolute_sibling = path.is_absolute()
        && !path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        && path.parent().and_then(|p| p.canonicalize().ok()).as_deref() == Some(parent);
    if name.starts_with(['.', '-'])
        || name.trim() != name
        || name.contains('\\')
        || terminal_text(name) != name
        || !(absolute_sibling || path == Path::new(name) || path == Path::new("..").join(name))
    {
        return Err("同じ親ディレクトリ直下の新しいパスを指定してください".into());
    }
    if branch.is_empty()
        || branch.len() > 255
        || branch.starts_with('-')
        || matches!(branch, "HEAD" | "@")
        || terminal_text(branch) != branch
    {
        return Err("ブランチ名が不正です".into());
    }
    git(
        &selected,
        &["check-ref-format", &format!("refs/heads/{branch}")],
    )?;
    check_filters(&selected)?;
    let dest = target.to_str().ok_or("作成先は UTF-8 で指定してください")?;
    // Git は既存の空ディレクトリも受け入れるため、先に排他的に確保する。
    let mut dir = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.create(&target)
        .map_err(|e| format!("作成先を確保できません: {e}"))?;
    if let Err(err) = git(
        &selected,
        &[
            "worktree",
            "add",
            "--no-track",
            "-b",
            branch,
            "--",
            dest,
            "HEAD",
        ],
    ) {
        // 途中まで作成されたファイルや他のプロセスの書き込みは消さない。
        let _ = std::fs::remove_dir(&target);
        return Err(err);
    }
    Ok(format!("作成しました: {branch} · {dest}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rex_edit::Scratch;
    use std::fs;

    fn repo() -> (Scratch, PathBuf) {
        let tmp = Scratch::new(&format!("worktree-{:?}", std::thread::current().id())).unwrap();
        let cwd = tmp.0.join("main");
        fs::create_dir(&cwd).unwrap();
        git(&cwd, &["init", "-q", "-b", "main"]).unwrap();
        fs::write(cwd.join("file"), "base\n").unwrap();
        git(&cwd, &["add", "file"]).unwrap();
        git(
            &cwd,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "base",
            ],
        )
        .unwrap();
        (tmp, cwd)
    }

    #[test]
    fn sibling_starts_at_head_and_inspection_uses_selected_tree() {
        let (tmp, cwd) = repo();
        fs::write(cwd.join("file"), "main-only\n").unwrap();
        let other = tmp.0.join("new tree");
        create(&cwd, "task/one", &other).unwrap();
        assert_eq!(fs::read_to_string(other.join("file")).unwrap(), "base\n");
        assert_eq!(fs::read_to_string(cwd.join("file")).unwrap(), "main-only\n");
        fs::write(other.join("file"), "changed\x1b[2J\n").unwrap();
        fs::write(other.join("new"), "untracked\n").unwrap();
        let report = inspect(&other).unwrap();
        assert!(
            report.contains("* task/one · 変更 1 · 未追跡 1") && report.contains("main · 変更 1"),
            "{report}"
        );
        assert!(
            report.contains("+changed")
                && !report.contains('\x1b')
                && !report.contains("main-only")
        );
        fs::write(other.join("file"), "x".repeat(DIFF_LIMIT * 2)).unwrap();
        let report = inspect(&other).unwrap();
        assert!(report.contains("差分を省略") && report.len() < DIFF_LIMIT);
    }

    #[test]
    fn rejects_existing_and_unsafe_destinations_and_branches() {
        let (tmp, cwd) = repo();
        let occupied = tmp.0.join("occupied");
        fs::create_dir(&occupied).unwrap();
        for bad in [
            &occupied,
            &cwd.join("child"),
            Path::new("../../escape"),
            Path::new("--force"),
        ] {
            assert!(create(&cwd, "unused", bad).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.0.join("missing"), tmp.0.join("link")).unwrap();
            assert!(create(&cwd, "unused", Path::new("link")).is_err());
        }
        for branch in ["main", "--force", "@{-1}", "foo..bar", "bad\nname"] {
            assert!(create(&cwd, branch, Path::new("fresh")).is_err());
        }
        assert!(!tmp.0.join("fresh").exists());
        assert!(fs::read_dir(occupied).unwrap().next().is_none());
        assert_eq!(git(&cwd, &["branch", "--list"]).unwrap().trim(), "* main");
    }

    #[cfg(unix)]
    #[test]
    fn disables_hooks_and_refuses_external_filters() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, cwd) = repo();
        let hook = cwd.join(".git/hooks/post-checkout");
        fs::write(&hook, "#!/bin/sh\ntouch hook-ran\nexit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        create(&cwd, "other", Path::new("../other")).unwrap();
        assert!(!tmp.0.join("other/hook-ran").exists());
        git(
            &cwd,
            &["config", "filter.example.clean", "touch filter-ran"],
        )
        .unwrap();
        fs::write(cwd.join(".gitattributes"), "file filter=example\n").unwrap();
        fs::write(cwd.join("file"), "different\n").unwrap();
        assert!(inspect(&cwd).unwrap().contains("比較不能"));
        assert!(create(&cwd, "blocked", Path::new("blocked")).is_err());
        assert!(!cwd.join("filter-ran").exists());
    }
}
