use crate::{ael, backend::terminal_text, rex_edit::Scratch};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

const FILE_LIMIT: usize = 256 * 1024;
const TOTAL_LIMIT: usize = 16 * 1024 * 1024;
const PATCH_LIMIT: usize = 128 * 1024;

pub struct Snapshot {
    root: PathBuf,
    files: BTreeMap<String, String>,
    skipped: BTreeSet<String>,
    partial: bool,
}

fn sensitive(name: &str) -> bool {
    name.split('/').any(|part| {
        let part = part.to_ascii_lowercase();
        matches!(
            part.as_str(),
            "" | "."
                | ".."
                | ".git"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | ".npmrc"
                | ".netrc"
                | ".pypirc"
                | ".agent-desk-note.md"
        ) || part.starts_with(".env")
            || part.starts_with("id_rsa")
            || part.starts_with("id_ed25519")
            || part.starts_with("id_ecdsa")
            || part.starts_with("id_dsa")
            || [
                "secret",
                "credential",
                "password",
                "token",
                "private_key",
                "private-key",
            ]
            .iter()
            .any(|s| part.contains(s))
            || [".pem", ".key", ".p12", ".pfx", ".jks", ".env"]
                .iter()
                .any(|s| part.ends_with(s))
    })
}

fn read_text(path: &Path, remaining: &mut usize) -> io::Result<Option<String>> {
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    // 親ディレクトリがリンクに差し替わった場合も外部ファイルを読まない。
    let limit = FILE_LIMIT.min(*remaining);
    if !meta.is_file() || meta.len() > limit as u64 || path.canonicalize()? != path {
        return Err(io::Error::other("比較対象外"));
    }
    let file = fs::File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // 検査から open までの差し替えや、外部ファイルへのハードリンクを除外する。
        let opened = file.metadata()?;
        if opened.nlink() != 1
            || (opened.dev(), opened.ino()) != (meta.dev(), meta.ino())
            || path.canonicalize()? != path
        {
            return Err(io::Error::other("比較対象外"));
        }
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    *remaining = remaining.saturating_sub(bytes.len());
    if bytes.len() > limit || bytes.contains(&0) {
        return Err(io::Error::other("上限超過またはバイナリ"));
    }
    String::from_utf8(bytes).map(Some).map_err(io::Error::other)
}

impl Snapshot {
    pub fn capture() -> io::Result<Self> {
        Self::at(&std::env::current_dir()?)
    }

    fn at(cwd: &Path) -> io::Result<Self> {
        let root =
            ael::git_root(cwd).map_err(|_| io::Error::other("Git ルートを取得できません"))?;
        let (status, list, warnings) = ael::run(Command::new("git").current_dir(&root).args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ]))?;
        if !status.success() || !warnings.is_empty() || (!list.is_empty() && !list.ends_with(&[0]))
        {
            return Err(io::Error::other("Git ファイル一覧を取得できません"));
        }
        let mut snapshot = Self {
            root,
            files: BTreeMap::new(),
            skipped: BTreeSet::new(),
            partial: false,
        };
        let mut remaining = TOTAL_LIMIT;
        for (i, raw) in list
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .enumerate()
        {
            // 一覧を途中で切ると、並び順の変化を追加・削除と誤認する。
            if i >= 4096 {
                return Err(io::Error::other("ファイル数の上限 (4096) を超えました"));
            }
            let Ok(name) = std::str::from_utf8(raw) else {
                snapshot.partial = true;
                continue;
            };
            if sensitive(name) || terminal_text(name) != name || name.contains('\\') {
                snapshot.partial = true;
                continue;
            }
            match read_text(&snapshot.root.join(name), &mut remaining) {
                Ok(Some(text)) => {
                    snapshot.files.insert(name.into(), text);
                }
                Ok(None) => {}
                Err(_) => {
                    snapshot.skipped.insert(name.into());
                }
            }
        }
        Ok(snapshot)
    }

    pub fn finish(self) -> io::Result<String> {
        let after = Self::at(&self.root)?;
        if self.root != after.root {
            return Err(io::Error::other("Git ルートが変わりました"));
        }
        let mut partial =
            self.partial || after.partial || !self.skipped.is_empty() || !after.skipped.is_empty();
        let scratch = Scratch::new(&format!("diff-{:?}", std::thread::current().id()))?;
        for dir in ["a", "b"] {
            fs::create_dir(scratch.0.join(dir))?;
        }
        let mut changed = false;
        for name in self
            .files
            .keys()
            .chain(after.files.keys())
            .collect::<BTreeSet<_>>()
        {
            let old = self.files.get(name);
            let new = after.files.get(name);
            if old == new || self.skipped.contains(name) || after.skipped.contains(name) {
                continue;
            }
            // 新たに ignore されたファイルを削除として表示しない。
            if new.is_none()
                && !matches!(self.root.join(name).symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
            {
                partial = true;
                continue;
            }
            for (dir, text) in [("a", old), ("b", new)] {
                if let Some(text) = text {
                    let path = scratch.0.join(dir).join(name);
                    fs::create_dir_all(path.parent().unwrap())?;
                    fs::write(path, text)?;
                }
            }
            changed = true;
        }
        let mut review = String::from(
            "ターン前後の作業ツリー差分（同時編集を含む、Git 無視対象の未追跡ファイルは除外）\n",
        );
        if partial {
            review.push_str("一部比較不能: 機密候補・リンク・バイナリ・読取不能・上限超過等を除外（UTF-8、256 KiB/件、計 16 MiB）。\n");
        }
        if !changed {
            if !partial {
                review.push_str("テキストの変更なし。\n");
            }
            return Ok(review);
        }
        let (status, patch, _) = ael::run(Command::new("git").current_dir(&scratch.0).args([
            "--no-optional-locks",
            "-c",
            "core.quotePath=false",
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--no-color",
            "--no-prefix",
            "-U0",
            "--",
            "a",
            "b",
        ]))?;
        if status.code() != Some(1) || patch.is_empty() {
            return Err(io::Error::other("差分を生成できません"));
        }
        review.push_str("\n```diff\n");
        let start = review.len();
        for line in String::from_utf8_lossy(&patch).split_terminator('\n') {
            let line = terminal_text(line);
            if review.len() - start + line.len() + 1 > PATCH_LIMIT {
                review.push_str("```\n差分を省略しました（表示上限 128 KiB）。\n");
                return Ok(review);
            }
            review.push_str(&line);
            review.push('\n');
        }
        review.push_str("```\n");
        Ok(review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> Scratch {
        let dir = Scratch::new(&format!("diff-test-{:?}", std::thread::current().id())).unwrap();
        git(&dir.0, &["init", "-q"]);
        dir
    }

    fn git(root: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn compares_worktree_not_index_and_preserves_both() {
        let dir = repo();
        let root = &dir.0;
        fs::write(root.join("edited"), "staged\n").unwrap();
        fs::write(root.join("removed"), "gone\n").unwrap();
        git(root, &["add", "-f", "edited", "removed"]);
        let index = fs::read(root.join(".git/index")).unwrap();
        fs::write(root.join("edited"), "before\n").unwrap();
        let before = Snapshot::at(root).unwrap();
        fs::write(root.join("edited"), "after\n").unwrap();
        fs::remove_file(root.join("removed")).unwrap();
        fs::write(root.join("new file"), "added\x1b[2J\n").unwrap();
        let diff = before.finish().unwrap();
        assert!(
            diff.contains("-before\n+after\n") && !diff.contains("staged"),
            "{diff}"
        );
        assert!(diff.contains("-gone") && diff.contains("+added") && !diff.contains('\x1b'));
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
        assert_eq!(fs::read(root.join("edited")).unwrap(), b"after\n");
        assert!(!root.join("removed").exists());
    }

    #[test]
    fn exclusions_do_not_imply_deletion_or_clean_state() {
        let dir = repo();
        let root = &dir.0;
        fs::write(root.join(".git/info/exclude"), "ignored\n").unwrap();
        fs::write(root.join("ignored"), "ignored-data").unwrap();
        fs::write(root.join("binary"), "previous").unwrap();
        let before = Snapshot::at(root).unwrap();
        assert!(!before.files.contains_key("ignored"));
        fs::write(root.join("binary"), b"data\0").unwrap();
        fs::write(root.join("large"), vec![b'x'; FILE_LIMIT + 1]).unwrap();
        fs::write(root.join(".env.local"), "private").unwrap();
        let diff = before.finish().unwrap();
        assert!(
            diff.contains("一部比較不能") && !diff.contains("変更なし"),
            "{diff}"
        );
        assert!(!diff.contains("```diff"));
    }

    #[cfg(unix)]
    #[test]
    fn skips_linked_files_and_directories() {
        let dir = repo();
        let outside = Scratch::new("diff-outside").unwrap();
        fs::write(outside.0.join("data"), "outside").unwrap();
        fs::create_dir(dir.0.join("nested")).unwrap();
        fs::write(dir.0.join("nested/data"), "inside").unwrap();
        git(&dir.0, &["add", "-f", "nested/data"]);
        let before = Snapshot::at(&dir.0).unwrap();
        fs::remove_dir_all(dir.0.join("nested")).unwrap();
        std::os::unix::fs::symlink(&outside.0, dir.0.join("nested")).unwrap();
        fs::hard_link(outside.0.join("data"), dir.0.join("linked")).unwrap();
        let diff = before.finish().unwrap();
        assert!(
            diff.contains("一部比較不能") && !diff.contains("```diff"),
            "{diff}"
        );
    }

    #[test]
    fn marks_truncation_and_does_not_show_newly_ignored_content() {
        let dir = repo();
        let root = &dir.0;
        fs::write(root.join("hidden"), "formerly visible").unwrap();
        let before = Snapshot::at(root).unwrap();
        fs::write(root.join(".git/info/exclude"), "hidden\n").unwrap();
        fs::write(root.join("long"), vec![b'x'; PATCH_LIMIT]).unwrap();
        let diff = before.finish().unwrap();
        assert!(diff.contains("一部比較不能") && !diff.contains("formerly visible"));
        assert!(diff.contains("差分を省略") && diff.len() < PATCH_LIMIT);
    }

    #[test]
    fn distinguishes_unchanged_from_missing_repository() {
        let dir = repo();
        let before = Snapshot::at(&dir.0).unwrap();
        assert!(before.finish().unwrap().contains("変更なし"));
        let before = Snapshot::at(&dir.0).unwrap();
        drop(dir);
        assert!(before.finish().is_err());
    }
}
