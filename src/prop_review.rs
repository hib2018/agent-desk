use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct SendCheck {
    root: PathBuf,
    session: String,
    proposal: String,
    digest: String,
}

impl SendCheck {
    pub fn validate(&self, session: &str, text: &str) -> io::Result<()> {
        let review = Review::reopen(&self.root, &self.proposal)?;
        if self.session != session || review.fingerprint(&self.root, text)? != self.digest {
            return Err(io::Error::other("送信先または承認範囲が変わりました"));
        }
        Ok(())
    }
}

const LIMIT: u64 = 1024 * 1024;
const BASE: &str = "prop-review-tmp";
const PROPOSAL: &str = "proposal.txt";
const RESULT: &str = "proposal.review.txt";

// Go 版でも読めるコメントにし、同文の手入力とは先頭の JSON エスケープで区別する。
const REJECTED: &str = r#"Comment: "\u005b却下] 改訂版から除外してください。""#;

#[derive(Default)]
pub enum Answer {
    #[default]
    Pending,
    Approved,
    Rejected,
    ChangeRequested(String),
}

pub struct Item {
    pub topic: String,
    pub answer: Answer,
}

pub struct Review {
    pub name: String,
    pub title: String,
    pub items: Vec<Item>,
    pub links: BTreeMap<usize, String>,
    pub saved: bool,
    source: String,
}

fn directory(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::other(
            "レビュー用ディレクトリにリンクや通常ファイルは使えません",
        ))
    }
}

fn read_text(path: &Path) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("レビューには通常ファイルが必要です"));
    }
    let mut text = String::new();
    File::open(path)?
        .take(LIMIT + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(io::Error::other("レビュー用ファイルが大きすぎます"));
    }
    Ok(text)
}

fn display_title(dir: &Path, name: &str) -> String {
    if let Ok(title) = read_text(&dir.join("title.txt"))
        && !title.is_empty()
        && title.len() <= 256
        && title.trim() == title
        && !title.contains(char::is_control)
        && !title.contains('\u{fffd}')
    {
        return title;
    }
    let request = read_text(&dir.join("request.txt")).unwrap_or_default();
    let line = request
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let title = line.strip_prefix("$prop-review ").unwrap_or(line).trim();
    if title.is_empty() || title == "$prop-review" || title.contains(char::is_control) {
        return name.to_owned();
    }
    title.to_owned()
}

pub fn list(root: &Path) -> io::Result<Vec<(String, String)>> {
    let base = root.join(BASE);
    match directory(&base) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    }
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&base)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if review_suffix(&name).is_none() {
            continue;
        }
        let path = entry.path();
        match fs::symlink_metadata(path.join(RESULT)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            _ => continue,
        }
        if let Ok(meta) = fs::symlink_metadata(path.join(PROPOSAL))
            && meta.is_file()
        {
            candidates.push((meta.modified().unwrap_or(UNIX_EPOCH), name));
        }
    }
    candidates.sort_unstable_by(|a, b| b.cmp(a));
    Ok(candidates
        .into_iter()
        .map(|(_, name)| {
            let title = display_title(&base.join(&name), &name);
            (name, title)
        })
        .collect())
}

fn review_suffix(name: &str) -> Option<&str> {
    let suffix = name.strip_prefix("review.")?;
    (!suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)))
    .then_some(suffix)
}

fn review_dir(root: &Path, name: &str) -> io::Result<PathBuf> {
    review_suffix(name).ok_or_else(|| io::Error::other("提案名が不正です"))?;
    let base = root.join(BASE);
    directory(&base)?;
    let path = base.join(name);
    directory(&path)?;
    Ok(path)
}

fn parse(source: &str) -> io::Result<Vec<Item>> {
    let mut lines = source.lines();
    let mut topics = BTreeSet::new();
    let mut items = Vec::new();
    while let Some(topic) = lines.find(|line| !line.trim().is_empty()).map(str::trim) {
        if topic.contains(|c: char| c == '\u{fffd}' || c.is_control())
            || !topics.insert(topic)
            || lines.next().map(str::trim) != Some("Approval/Comment:")
        {
            return Err(io::Error::other(
                "提案の形式が不正です（見出しの重複、制御文字、または空でない承認欄）",
            ));
        }
        items.push(Item {
            topic: topic.into(),
            answer: Answer::Pending,
        });
    }
    if items.is_empty() {
        return Err(io::Error::other("提案項目がありません"));
    }
    Ok(items)
}

impl Review {
    pub fn open(root: &Path, name: &str) -> io::Result<Self> {
        let path = review_dir(root, name)?;
        let source = read_text(&path.join(PROPOSAL))?;
        let items = parse(&source)?;
        Ok(Self {
            name: name.into(),
            title: display_title(&path, name),
            items,
            links: BTreeMap::new(),
            saved: false,
            source,
        })
    }

    // この画面が保存した形式だけを読み戻し、項目順や判定の不一致は許容しない。
    pub fn reopen(root: &Path, name: &str) -> io::Result<Self> {
        let mut review = Self::open(root, name)?;
        let result = read_text(&review_dir(root, name)?.join(RESULT))?;
        let mut lines = result.lines();
        for item in &mut review.items {
            let invalid = || io::Error::other("提案と保存結果が一致しません");
            if lines.next() != Some(&item.topic) {
                return Err(invalid());
            }
            item.answer = match lines
                .next()
                .and_then(|line| line.strip_prefix("Approval/Comment:"))
            {
                Some("Approved") => Answer::Approved,
                Some("") => Answer::Pending,
                Some(REJECTED) => Answer::Rejected,
                Some(value) => Answer::ChangeRequested(serde_json::from_str(
                    value.strip_prefix("Comment: ").ok_or_else(invalid)?,
                )?),
                None => return Err(invalid()),
            };
            if lines.next() != Some("") {
                return Err(invalid());
            }
        }
        if result != review.result_text()? {
            return Err(io::Error::other("保存結果の形式が異なります"));
        }
        review.saved = true;
        Ok(review)
    }

    pub fn send_check(&self, root: &Path, session: &str, text: &str) -> io::Result<SendCheck> {
        Ok(SendCheck {
            root: root.to_owned(),
            proposal: self.name.clone(),
            session: session.to_owned(),
            digest: self.fingerprint(root, text)?,
        })
    }

    pub fn fingerprint(&self, root: &Path, prompt: &str) -> io::Result<String> {
        let path = review_dir(root, &self.name)?;
        self.check_source(&path)?;
        let result = self.result_text()?;
        if !self.saved || result != read_text(&path.join(RESULT))? {
            return Err(io::Error::other("保存後にレビュー結果が変わりました"));
        }
        let payload = serde_json::to_vec(&(&self.name, &self.source, result, prompt))?;
        // -w を指定せず、会話本文を Git オブジェクトとして保存しない。
        let mut child = Command::new("git")
            .current_dir(root)
            .args(["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let written = child.stdin.take().unwrap().write_all(&payload);
        let output = child.wait_with_output()?;
        written?;
        if !output.status.success() {
            return Err(io::Error::other("提案の版を確認できません"));
        }
        let digest = String::from_utf8(output.stdout).map_err(io::Error::other)?;
        let digest = digest.trim();
        if !matches!(digest.len(), 40 | 64) || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other("不正な Git ハッシュです"));
        }
        Ok(digest.to_owned())
    }

    fn check_source(&self, path: &Path) -> io::Result<()> {
        if read_text(&path.join(PROPOSAL))? != self.source {
            return Err(io::Error::other(
                "開いた後に提案が変わりました。開き直してください",
            ));
        }
        Ok(())
    }

    pub fn save(&mut self, root: &Path) -> io::Result<()> {
        let path = review_dir(root, &self.name)?;
        let relative = Path::new(BASE).join(&self.name).join(RESULT);
        if !Command::new("git")
            .current_dir(root)
            .args(["check-ignore", "-q", "--"])
            .arg(relative)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success()
        {
            return Err(io::Error::other(
                "レビュー結果が Git の除外対象ではありません。prop-review init または Git の設定を確認してください",
            ));
        }
        self.check_source(&path)?;
        let text = self.result_text()?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp = path.join(format!(".agent-desk-{}-{stamp}.tmp", std::process::id()));
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.write(true).create_new(true).open(&temp)?;
        let result = file
            .write_all(text.as_bytes())
            .and_then(|()| self.check_source(&path))
            .and_then(|()| fs::hard_link(&temp, path.join(RESULT)));
        let _ = fs::remove_file(&temp);
        result?;
        self.saved = true;
        Ok(())
    }

    fn result_text(&self) -> io::Result<String> {
        let mut text = String::new();
        for item in &self.items {
            text.push_str(&item.topic);
            text.push_str("\nApproval/Comment:");
            match &item.answer {
                Answer::Pending => {}
                Answer::Approved => text.push_str("Approved"),
                Answer::Rejected => text.push_str(REJECTED),
                Answer::ChangeRequested(comment) => {
                    if comment.is_empty() || comment.len() as u64 > LIMIT {
                        return Err(io::Error::other("コメントが空か上限を超えています"));
                    }
                    text.push_str("Comment: ");
                    // JSON の引用文字列はここで使う範囲では Go の strconv.Unquote でも読める。
                    text.push_str(&serde_json::to_string(comment)?);
                }
            }
            text.push_str("\n\n");
        }
        Ok(text)
    }

    pub fn approved(&self) -> bool {
        !self.items.is_empty()
            && self
                .items
                .iter()
                .all(|item| matches!(item.answer, Answer::Approved))
    }

    pub fn all_rejected(&self) -> bool {
        self.items
            .iter()
            .all(|item| matches!(item.answer, Answer::Rejected))
    }

    fn request_kind(&self) -> &'static str {
        if self.approved() {
            "実装依頼"
        } else {
            "改訂依頼"
        }
    }

    pub fn request(&self, root: &Path) -> io::Result<String> {
        if !self.saved {
            return Err(io::Error::other("レビュー結果が未保存です"));
        }
        let path = review_dir(root, &self.name)?;
        self.check_source(&path)?;
        if read_text(&path.join(RESULT))? != self.result_text()? {
            return Err(io::Error::other("保存後にレビュー結果が変わりました"));
        }
        if self.all_rejected() {
            return Err(io::Error::other("全項目が却下されたため依頼は作成しません"));
        }
        let mut text = format!("{}: {BASE}/{}/{RESULT}\n", self.request_kind(), self.name);
        if self.approved() {
            text.push_str("以下の承認範囲だけを実装してください。各項目の動作を確認し、実行したテスト・結果と未確認事項を報告してください。\n");
        } else {
            text.push_str("実装せず、承認済みの内容を制約として維持し、却下項目を除外し、変更依頼と未確認事項を反映した別の提案を作成してください。元の提案・結果は上書きせず、改訂版は全件未確認として再レビューに回してください。改訂版の proposal.txt と同じディレクトリに、内容を表す3〜5語程度の短い題名を title.txt として1行で保存してください。\n");
        }
        text.push_str(&self.decisions()?);
        Ok(text)
    }

    // ワーカーへ渡す版は本文全体で固定し、同じ項目名でも原文の変更を見逃さない。
    pub fn implementation(root: &Path, name: &str) -> io::Result<(String, String)> {
        let review = Self::reopen(root, name)?;
        if !review.approved() {
            return Err(io::Error::other("全項目の承認が必要です"));
        }
        Ok((review.request(root)?, review.source))
    }

    pub fn original_request(&self, root: &Path) -> io::Result<String> {
        read_text(&review_dir(root, &self.name)?.join("request.txt"))
    }

    pub fn decisions(&self) -> io::Result<String> {
        let mut text = String::new();
        for (i, item) in self.items.iter().enumerate() {
            let status = match &item.answer {
                Answer::Pending => "未確認",
                Answer::Approved => "承認済み",
                Answer::Rejected => "却下",
                Answer::ChangeRequested(_) => "変更依頼",
            };
            text.push_str(&format!("\n{}. [{status}] {}", i + 1, item.topic));
            if let Answer::ChangeRequested(comment) = &item.answer {
                text.push_str(&format!("\n   指摘: {}", serde_json::to_string(comment)?));
            }
        }
        Ok(text)
    }

    pub fn load_links(&mut self, root: &Path, state: &Path) -> io::Result<()> {
        let text = match read_text(state) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let (repo, source, links): (PathBuf, String, BTreeMap<usize, String>) =
            serde_json::from_str(&text)?;
        if repo == root && source == self.source {
            self.links = links
                .into_iter()
                .filter(|(index, _)| *index < self.items.len())
                .collect();
        }
        Ok(())
    }

    pub fn encode_links(&self, root: &Path) -> io::Result<Vec<u8>> {
        self.check_source(&review_dir(root, &self.name)?)?;
        let data = serde_json::to_vec(&(root, &self.source, &self.links))?;
        if data.len() as u64 > LIMIT {
            return Err(io::Error::other("関連仕様の保存上限を超えています"));
        }
        Ok(data)
    }
}

#[test]
fn rejects_duplicates_and_never_carries_answers_into_a_new_proposal() {
    let row = "設計を確認する\r\nApproval/Comment:\r\n";
    assert_eq!(parse(row).unwrap()[0].topic, "設計を確認する");
    assert!(parse(&row.repeat(2)).is_err());
    assert!(parse("設計を確認する\nApproval/Comment:Approved\n").is_err());
    assert!(review_suffix("review.../outside").is_none());
}

#[test]
fn saves_compatible_results_without_replacing_an_existing_or_stale_review() {
    let root = std::env::temp_dir().join(format!("agent-desk-prop-test-{}", std::process::id()));
    let folder = root.join(BASE).join("review.123");
    fs::create_dir_all(&folder).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    assert!(
        Command::new("git")
            .current_dir(&root)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
    let source = "仕様を守る\nApproval/Comment:\n\nテストを確認する\nApproval/Comment:\n";
    let proposal = folder.join(PROPOSAL);
    fs::write(&proposal, source).unwrap();
    fs::write(folder.join("request.txt"), "$prop-review 元の依頼").unwrap();
    assert_eq!(display_title(&folder, "review.123"), "元の依頼");
    fs::write(folder.join("title.txt"), "不正\nな題名").unwrap();
    assert_eq!(display_title(&folder, "review.123"), "元の依頼");
    fs::write(folder.join("title.txt"), "レビュー操作の改善").unwrap();
    let mut review = Review::open(&root, "review.123").unwrap();
    assert_eq!(review.title, "レビュー操作の改善");
    review.items[0].answer = Answer::Approved;
    review.items[1].answer = Answer::ChangeRequested("確認 \"引用\"".into());
    assert!(review.save(&root).is_err());
    fs::write(root.join(".git/info/exclude"), "/prop-review-tmp/\n").unwrap();
    fs::write(&proposal, format!("追加\nApproval/Comment:\n\n{source}")).unwrap();
    assert!(
        review
            .save(&root)
            .unwrap_err()
            .to_string()
            .contains("提案が変わりました")
    );
    fs::write(&proposal, source).unwrap();
    review.save(&root).unwrap();
    let output = folder.join(RESULT);
    let expected = "仕様を守る\nApproval/Comment:Approved\n\nテストを確認する\nApproval/Comment:Comment: \"確認 \\\"引用\\\"\"\n\n";
    assert_eq!(fs::read_to_string(&output).unwrap(), expected);
    assert_eq!(
        review.save(&root).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read_to_string(&output).unwrap(), expected);
    let reopened = Review::reopen(&root, "review.123").unwrap();
    let digest = review.fingerprint(&root, "依頼").unwrap();
    assert_eq!(reopened.fingerprint(&root, "依頼").unwrap(), digest);
    assert_ne!(reopened.fingerprint(&root, "別の依頼").unwrap(), digest);
    assert!(list(&root).unwrap().is_empty());
    let prompt = review.request(&root).unwrap();
    assert!(
        prompt.starts_with("改訂依頼")
            && prompt.contains("[変更依頼] テストを確認する")
            && prompt.contains("指摘: ")
    );
    use crate::{
        backend::Provider,
        workflow::{Assignments, Handoff, Stage},
    };
    let mut owners = Assignments::default();
    let mut route = Handoff::new(&review, &root, None, "実装", Provider::Fx, &owners).unwrap();
    assert_eq!(route.stage, Stage::Plan);
    route.assign(&mut owners);
    assert_eq!(route.target, Provider::Pi);
    let plan = route
        .prompt(&review, &root, Some("diff-only"), Some("test-only"))
        .unwrap();
    assert!(
        !plan.contains("diff-only")
            && !plan.contains("test-only")
            && !plan.contains("元の依頼")
            && !plan.contains("仕様を守る")
    );
    route.include = [true; 4];
    let plan = route
        .prompt(&review, &root, Some("diff-only"), Some("test-only"))
        .unwrap();
    assert!(
        plan.contains("diff-only")
            && plan.contains("test-only")
            && plan.contains("元の依頼")
            && plan.contains("仕様を守る")
    );
    route.advance(Provider::Fx, &owners);
    assert_eq!(route.stage, Stage::Implement);
    assert!(
        route
            .prompt(&review, &root, Some("diff"), Some("result"))
            .is_err()
    );
    fs::write(&output, "changed").unwrap();
    assert!(review.request(&root).is_err());
    let rejected_dir = root.join(BASE).join("review.rejected");
    fs::create_dir(&rejected_dir).unwrap();
    fs::write(rejected_dir.join(PROPOSAL), source).unwrap();
    let mut rejected = Review::open(&root, "review.rejected").unwrap();
    for item in &mut rejected.items {
        item.answer = Answer::Rejected;
    }
    rejected.save(&root).unwrap();
    let reopened = Review::reopen(&root, "review.rejected").unwrap();
    assert!(reopened.all_rejected());
    assert!(Handoff::new(&reopened, &root, None, "", Provider::Fx, &owners).is_err());
    assert!(reopened.request(&root).is_err());
    for (name, approved) in [("review.456", false), ("review.789", true)] {
        let dir = root.join(BASE).join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(PROPOSAL), source).unwrap();
        let mut next = Review::open(&root, name).unwrap();
        assert!(next.request(&root).is_err());
        next.items[0].answer = Answer::Approved;
        if approved {
            next.items[1].answer = Answer::Approved;
        }
        next.save(&root).unwrap();
        let prompt = next.request(&root).unwrap();
        assert_eq!(prompt.starts_with("実装依頼"), approved);
        assert_eq!(prompt.contains("[未確認]"), !approved);
        let mut route = Handoff::new(&next, &root, None, "検証", Provider::Fx, &owners).unwrap();
        assert_eq!(
            route.stage,
            if approved {
                Stage::Implement
            } else {
                Stage::Plan
            }
        );
        assert_eq!(
            route.target,
            if approved { Provider::Fx } else { Provider::Pi }
        );
        route.include[1] = true;
        assert!(route.prompt(&next, &root, None, None).is_ok());
        fs::write(dir.join(PROPOSAL), "changed").unwrap();
        assert!(route.prompt(&next, &root, None, None).is_err());
        assert!(next.request(&root).is_err());
    }
}
