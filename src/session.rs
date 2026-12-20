use crate::{
    Message, Role,
    backend::{
        self, AgentBackend, Capabilities, Provider, SessionHistory, SessionInfo, terminal_text,
    },
};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{self, Read},
    ops::Range,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
pub const COMMENT_LIMIT: u64 = 1024 * 1024;

pub fn workspace_state() -> io::Result<PathBuf> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    std::env::current_dir()?.hash(&mut hash);
    Ok(state_dir()?.join(format!("workspace-{:016x}", hash.finish())))
}

pub fn comment_path(session: &str) -> io::Result<PathBuf> {
    let (provider, id) = Provider::split(session)?;
    Ok(workspace_state()?
        .join(provider.label())
        .join(format!("{id}.json")))
}

pub fn saved_path(session: &str, extension: &str) -> io::Result<PathBuf> {
    let path = comment_path(session)?.with_extension(extension);
    // 旧形式には接続先がないため、fx の読み込みにだけ使う。
    if Provider::split(session)?.0 == Provider::Fx && !path.try_exists()? {
        let legacy = state_dir()?.join(format!("{session}.{extension}"));
        if legacy.try_exists()? {
            return Ok(legacy);
        }
    }
    Ok(path)
}

fn known_sessions() -> io::Result<Vec<SessionInfo>> {
    let mut rows = Vec::new();
    for &provider in Provider::ALL.iter().filter(|p| **p != Provider::Fx) {
        let folder = workspace_state()?.join(provider.label());
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "session")
            {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let key = provider.key(id);
            if Provider::split(&key).is_err() {
                continue;
            }
            let mut cwd = String::new();
            File::open(&path)?.take(8192).read_to_string(&mut cwd)?;
            if std::path::Path::new(&cwd) != std::env::current_dir()? {
                continue;
            }
            let updated_at = entry
                .metadata()?
                .modified()?
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|s| s.as_secs() as i64);
            rows.push(SessionInfo {
                id: key,
                title: format!("{} · {id}", provider.label()),
                updated_at,
            });
        }
    }
    rows.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
    Ok(rows)
}

pub fn state_dir() -> io::Result<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .ok_or_else(|| io::Error::other("状態ディレクトリを決定できません"))?;
    Ok(state.join("agent-desk"))
}

pub fn write_private_state(path: &std::path::Path, data: &[u8]) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    let mut file = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        file.mode(0o600);
    }
    builder.recursive(true).create(path.parent().unwrap())?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = path.with_extension(format!("{}-{stamp}.tmp", std::process::id()));
    let mut file = file.write(true).create_new(true).open(&temp)?;
    let result = io::Write::write_all(&mut file, data).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

pub struct Branch {
    pub parent: String,
    pub user: bool,
    pub text: String,
    pub range: Range<usize>,
}

impl Branch {
    fn quote(&self) -> &str {
        &self.text[self.range.clone()]
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        let data = serde_json::to_vec(&(
            &self.parent,
            self.user,
            &self.text,
            self.range.start,
            self.range.end,
        ))?;
        if data.len() as u64 > COMMENT_LIMIT {
            return Err(io::Error::other("分岐元の発言が保存上限を超えています"));
        }
        Ok(data)
    }

    pub fn locate(&self, messages: &[Message]) -> Option<(usize, Range<usize>)> {
        let same_role = || {
            messages
                .iter()
                .enumerate()
                .filter(|(_, entry)| (entry.role == Role::User) == self.user)
        };
        let mut exact = same_role().filter(|(_, entry)| entry.text == self.text);
        if let Some((index, _)) = exact.next() {
            return exact.next().is_none().then(|| (index, self.range.clone()));
        }
        if self.range.is_empty() {
            return None;
        }
        // 再生時に発言の境界が変わっても、引用が一意なら復元できる。
        let mut matches = same_role().flat_map(|(index, entry)| {
            entry
                .text
                .match_indices(self.quote())
                .map(move |(at, text)| (index, at..at + text.len()))
        });
        let found = matches.next()?;
        matches.next().is_none().then_some(found)
    }
}

fn branch_path(session: &str) -> io::Result<PathBuf> {
    Ok(comment_path(session)?.with_extension("branch.json"))
}

pub fn read_branch(session: &str) -> io::Result<Option<Branch>> {
    let file = match File::open(saved_path(session, "branch.json")?) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    file.take(COMMENT_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > COMMENT_LIMIT {
        return Err(io::Error::other("分岐情報が大きすぎます"));
    }
    let (parent, user, text, start, end): (String, bool, String, usize, usize) =
        serde_json::from_slice(&bytes)?;
    branch_path(&parent)?;
    // 空範囲は発言だけを指し、旧形式の引用付き分岐も読み込む。
    if parent == session
        || ((start, end) != (0, 0)
            && !text
                .get(start..end)
                .is_some_and(|quote| !quote.trim().is_empty()))
    {
        return Err(io::Error::other("分岐元の情報が不正です"));
    }
    Ok(Some(Branch {
        parent,
        user,
        text,
        range: start..end,
    }))
}

pub enum SessionSwitch {
    Ordinary,
    Origin(Branch),
    Handoff,
    Peer(usize),
}

pub struct SessionRow {
    pub entry: SessionInfo,
    pub tree: Option<String>,
    pub alias: Option<String>,
    pub parent: Option<usize>,
    pub folded: bool,
    pub legacy_quote: Option<String>,
}

impl SessionRow {
    pub fn title(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.entry.title)
    }

    fn read_alias(&self) -> io::Result<String> {
        let mut title = String::new();
        File::open(saved_path(&self.entry.id, "title")?)?
            .take(241)
            .read_to_string(&mut title)?;
        if title.len() > 240 || title.trim().is_empty() || title.chars().any(char::is_control) {
            return Err(io::Error::other("表示名が不正です"));
        }
        Ok(title)
    }

    pub fn rename(&mut self, title: &str) -> io::Result<()> {
        let path = comment_path(&self.entry.id)?.with_extension("title");
        let title = title.trim();
        if title.is_empty() {
            write_private_state(&path, b"")?;
            self.alias = None;
        } else {
            write_private_state(&path, title.as_bytes())?;
            self.alias = Some(title.to_owned());
        }
        Ok(())
    }
}

fn session_rows(
    entries: Vec<SessionInfo>,
    branches: &BTreeMap<String, Branch>,
) -> (Vec<SessionRow>, usize) {
    let mut remaining: BTreeMap<_, _> = entries
        .into_iter()
        .enumerate()
        .map(|(i, entry)| (entry.id.clone(), (i, entry)))
        .collect();
    let mut children = BTreeMap::<&str, Vec<&str>>::new();
    for (id, branch) in branches {
        if remaining.contains_key(id) && remaining.contains_key(&branch.parent) {
            children.entry(&branch.parent).or_default().push(id);
        }
    }
    for siblings in children.values_mut() {
        siblings.sort_by_key(|id| remaining[*id].0);
    }
    let mut roots: Vec<_> = children
        .keys()
        .copied()
        .filter(|id| {
            !branches
                .get(*id)
                .is_some_and(|branch| remaining.contains_key(&branch.parent))
        })
        .collect();
    roots.sort_by_key(|id| remaining[*id].0);
    let mut rows = Vec::new();
    for root in roots {
        let mut stack = vec![(root, String::new(), true, None)];
        while let Some((id, indent, last, parent)) = stack.pop() {
            let Some((_, entry)) = remaining.remove(id) else {
                continue;
            };
            let tree = if id == root {
                "main  ".to_owned()
            } else {
                format!("{indent}{}", if last { "└─ " } else { "├─ " })
            };
            let legacy_quote = branches.get(id).filter(|b| !b.range.is_empty()).map(|b| {
                terminal_text(&b.quote().split_whitespace().collect::<Vec<_>>().join(" "))
                    .chars()
                    .take(48)
                    .collect()
            });
            let index = rows.len();
            rows.push(SessionRow {
                entry,
                tree: Some(tree),
                alias: None,
                parent,
                folded: false,
                legacy_quote,
            });
            if let Some(siblings) = children.get(id) {
                let mut next = indent;
                if id != root && next.chars().count() < 18 {
                    next.push_str(if last { "   " } else { "│  " });
                }
                stack.extend(siblings.iter().enumerate().rev().map(|(i, child)| {
                    (*child, next.clone(), i + 1 == siblings.len(), Some(index))
                }));
            }
        }
    }
    let grouped = rows.len();
    let mut others: Vec<_> = remaining.into_values().collect();
    others.sort_by_key(|(i, _)| *i);
    rows.extend(others.into_iter().map(|(_, entry)| SessionRow {
        entry,
        tree: None,
        alias: None,
        parent: None,
        folded: false,
        legacy_quote: None,
    }));
    (rows, grouped)
}

#[test]
fn branch_tree_groups_nested_sessions_without_hiding_unrelated_sessions() {
    let branch = |parent: &str, text: &str| Branch {
        parent: parent.into(),
        user: false,
        text: text.into(),
        range: 0..text.len(),
    };
    let entries = ["nested", "other", "latest", "first", "root"]
        .into_iter()
        .map(|id| SessionInfo {
            id: id.into(),
            title: id.into(),
            updated_at: None,
        })
        .collect();
    let branches = BTreeMap::from([
        ("first".into(), branch("root", "First")),
        ("latest".into(), branch("root", "Latest")),
        ("nested".into(), branch("latest", "Nested")),
    ]);
    let (mut rows, grouped) = session_rows(entries, &branches);
    assert_eq!(grouped, 4);
    let mut filter = SessionFilter::default();
    rows[1].folded = true;
    assert_eq!(filter.visible(&rows), [0, 1, 3, 4]);
    rows[0].folded = true;
    assert_eq!(filter.visible(&rows), [0, 4]);
    rows[2].alias = Some("別案 API".into());
    filter.query = "案 api".into();
    assert_eq!(filter.visible(&rows), [2]);
    assert_eq!(rows[2].legacy_quote.as_deref(), Some("Nested"));
    assert_eq!(
        rows.iter()
            .map(|row| (row.entry.id.as_str(), row.tree.as_deref()))
            .collect::<Vec<_>>(),
        [
            ("root", Some("main  ")),
            ("latest", Some("├─ ")),
            ("nested", Some("│  └─ ")),
            ("first", Some("└─ ")),
            ("other", None),
        ]
    );
}

#[test]
fn branch_origin_restores_wrapped_quote_without_guessing_between_matches() {
    let branch = Branch {
        parent: "root".into(),
        user: false,
        text: "a引用z".into(),
        range: 1..7,
    };
    let entry = |id, text: &str| Message {
        id,
        role: Role::Agent,
        text: text.into(),
        attachments: Vec::new(),
    };
    let mut messages = vec![entry(0, "別の引用"), entry(1, "a引用z")];
    assert_eq!(branch.locate(&messages), Some((1, 1..7)));
    messages[1].text = "引用".into();
    assert!(branch.locate(&messages).is_none());
    messages.remove(0);
    assert_eq!(branch.locate(&messages), Some((0, 0..6)));
}

pub fn list(session: &mut dyn AgentBackend) -> backend::BackendResult<(Vec<SessionRow>, usize)> {
    let mut entries = session.list_sessions()?;
    entries.retain(|row| matches!(Provider::split(&row.id), Ok((Provider::Fx, _))));
    entries.extend(known_sessions()?);
    let branches = entries
        .iter()
        .filter_map(|entry| {
            read_branch(&entry.id)
                .ok()
                .flatten()
                .map(|branch| (entry.id.clone(), branch))
        })
        .collect();
    let (mut rows, grouped) = session_rows(entries, &branches);
    for row in &mut rows {
        row.alias = row.read_alias().ok();
    }
    Ok((rows, grouped))
}

pub fn fork(session: &mut dyn AgentBackend, branch: Branch) -> backend::BackendResult<String> {
    let data = branch.encode()?;
    let id = session.fork(&branch.parent)?;
    branch_path(&id)
        .and_then(|path| write_private_state(&path, &data))
        .map_err(|err| format!("分岐 {id} の情報を保存できません: {err}"))?;
    Ok(id)
}

pub type Loaded = (String, SessionHistory, Capabilities);

pub fn switch(
    session: &mut dyn AgentBackend,
    external: &mut Option<Box<dyn AgentBackend>>,
    active_abort: &std::sync::Mutex<Option<backend::Abort>>,
    provider: Provider,
    target: Option<String>,
) -> backend::BackendResult<Loaded> {
    let (id, history, caps, replacement) = if provider == Provider::Fx {
        let history = session.switch_session(target)?;
        (
            session.id().to_owned(),
            history,
            session.capabilities(),
            None,
        )
    } else {
        let (next, history) = provider.connect_external(target)?;
        let id = provider.key(next.id());
        let caps = next.capabilities();
        let saved = comment_path(&id).and_then(|path| {
            if caps.resume {
                write_private_state(
                    &path.with_extension("session"),
                    std::env::current_dir()?.as_os_str().as_encoded_bytes(),
                )
            } else {
                Ok(())
            }
        });
        if let Err(err) = saved {
            let _ = next.close();
            return Err(err.into());
        }
        (id, history, caps, Some(next))
    };
    *active_abort.lock().unwrap() = replacement.as_ref().map(|s| s.abort_handle());
    if let Some(old) = std::mem::replace(external, replacement) {
        let _ = old.close();
    }
    Ok((id, history, caps))
}

#[derive(Default)]
pub struct SessionFilter {
    pub query: String,
    pub searching: bool,
    pub rename: Option<String>,
}

impl SessionFilter {
    pub fn visible(&self, rows: &[SessionRow]) -> Vec<usize> {
        let query = self.query.to_lowercase();
        if !query.is_empty() {
            return rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| row.title().to_lowercase().contains(&query).then_some(i))
                .collect();
        }
        let mut hidden = vec![false; rows.len()];
        let mut visible = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            if row.parent.is_some_and(|p| hidden[p] || rows[p].folded) {
                hidden[i] = true;
            } else {
                visible.push(i);
            }
        }
        visible
    }

    pub fn editing(&self) -> bool {
        self.searching || self.rename.is_some()
    }

    pub fn edit(&mut self, text: Option<&str>, index: &mut usize) -> Result<(), String> {
        let value = if let Some(title) = &mut self.rename {
            title
        } else {
            *index = 1;
            &mut self.query
        };
        if let Some(text) = text {
            if value.len() + text.len() > 240 || text.chars().any(char::is_control) {
                return Err("1行・240バイト以内で入力してください".into());
            }
            value.push_str(text);
        } else {
            value.pop();
        }
        Ok(())
    }
}
