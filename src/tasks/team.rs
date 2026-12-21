mod auto;
use super::*;
use crate::agents::{Config, Desk};
pub use auto::Run;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Solo,
    Team,
    Auto,
}

impl Mode {
    pub fn next(self) -> Self {
        match self {
            Self::Solo => Self::Team,
            Self::Team => Self::Auto,
            Self::Auto => Self::Solo,
        }
    }
}

pub struct Planning {
    input: String,
    mode: Mode,
    session: String,
    roster: BTreeMap<String, Value>,
}

pub struct Plan {
    pub input: String,
    pub mode: Mode,
    group: Option<String>,
    session: String,
    items: Vec<Task>,
    additions: BTreeMap<String, Config>,
    roster: BTreeMap<String, Value>,
}

fn eligible(cfg: &Config) -> bool {
    cfg.allows("tasks") && cfg.allows("delegate")
}

const SKILL: &str = include_str!("../../skills/agent-desk-team/SKILL.md");

// Provider の履歴には送信用の本文が残るため、チャンク結合後に自動登録導入前の形式も含めて判定する。
pub(crate) fn planning_input(prompt: &str) -> Option<String> {
    if !prompt.starts_with("---\nname: agent-desk-team\n") {
        return None;
    }
    let (skill, envelope) = prompt.split_once("\nモード: ")?;
    let legacy = skill.starts_with("---\nname: agent-desk-team\ndescription: agent-desk の親チャットで作業を分解し、登録済みの担当に割り当てる計画を提案する。\n---\n")
        && skill.ends_with("作業パス・権限・コマンド・設定を JSON に追加しない。適任者がいないときは不足を説明する。\n");
    let previous = SKILL
        .split_once("- Auto で、単独で十分")
        .map(|(old, _)| old);
    let before_run = SKILL.split_once("- Auto 自律実行用").map(|(old, _)| old);
    if skill != SKILL && before_run != Some(skill) && previous != Some(skill) && !legacy {
        return None;
    }
    let (mode, data) = envelope.split_once("\n候補: ")?;
    if !matches!(mode, "Team" | "Auto") {
        return None;
    }
    let (candidates, request) = data.split_once("\n依頼: ")?;
    serde_json::from_str::<Vec<serde_json::Map<String, Value>>>(candidates).ok()?;
    serde_json::from_str::<String>(request).ok()
}

impl Planning {
    pub fn begin(
        mode: Mode,
        session: &str,
        text: &str,
        desk: &Desk,
    ) -> Result<(Self, String), String> {
        Self::begin_for(mode, session, text, desk, None)
    }
    pub(crate) fn begin_for(
        mode: Mode,
        session: &str,
        text: &str,
        desk: &Desk,
        provider: Option<Provider>,
    ) -> Result<(Self, String), String> {
        if mode == Mode::Solo || session.is_empty() {
            return Err("親セッションが必要です".into());
        }
        let mut roster = BTreeMap::new();
        let mut candidates = vec![];
        for (id, a) in &desk.manager.agents {
            if !eligible(&a.config) || provider.is_some_and(|p| p != a.config.provider) {
                continue;
            }
            roster.insert(id.clone(), a.config.value());
            // 親に渡す情報は担当選びに必要な項目に限り、個別指示やパスは送らない。
            candidates.push(json!({"id":id,"provider":a.config.provider.label(),"role":a.config.role,"stages":a.config.stages,"state":format!("{:?}",a.state)}));
        }
        let prompt = format!(
            "{SKILL}\nモード: {mode:?}\n候補: {}\n依頼: {}",
            Value::Array(candidates),
            json!(text)
        );
        Ok((
            Self {
                input: text.into(),
                mode,
                session: session.into(),
                roster,
            },
            prompt,
        ))
    }
    pub fn finish(self, session: &str, reply: &str, desk: &Desk) -> Result<Option<Plan>, String> {
        if self.session != session {
            return Err("親セッションが変更されました".into());
        }
        let reply = reply.trim();
        if self.mode == Mode::Auto && !reply.starts_with('{') {
            return Ok(None);
        }
        if reply.len() > 65536 {
            return Err("計画が大きすぎます".into());
        }
        let envelope: Value =
            serde_json::from_str(reply).map_err(|_| "計画 JSON ではないため未登録です")?;
        let solo = self.mode == Mode::Auto && envelope == json!({"solo":true});
        let fields = envelope.as_object().ok_or("計画は JSON オブジェクトです")?;
        if !solo
            && fields
                .keys()
                .any(|k| !matches!(k.as_str(), "agents" | "tasks"))
        {
            return Err("計画には agents と tasks のみ指定できます".into());
        }
        let array = |key: &str| match fields.get(key) {
            None => Ok(&[][..]),
            Some(Value::Array(v)) if v.len() <= 8 => Ok(v.as_slice()),
            _ => Err(format!("{key} は最大 8 件の配列です")),
        };
        let items = array("tasks")?;
        let agents = array("agents")?;
        if !solo && items.is_empty() && agents.is_empty() {
            return Err("担当またはタスクが必要です".into());
        }
        let mut plan = Plan {
            input: self.input,
            mode: self.mode,
            group: None,
            session: self.session,
            items: vec![],
            additions: BTreeMap::new(),
            roster: self.roster,
        };
        for agent in agents {
            // 親が指定できるのは識別情報だけ。起動・作業場所・個別指示は委ねない。
            if agent.as_object().is_none_or(|o| {
                o.keys()
                    .any(|k| !matches!(k.as_str(), "id" | "provider" | "role"))
            }) {
                return Err("新規担当は id・provider・role のみ指定できます".into());
            }
            let mut cfg = Config::parse(agent)?;
            if cfg.role.trim().is_empty()
                || cfg.role.chars().count() > 64
                || crate::backend::terminal_text(&cfg.role) != cfg.role
            {
                return Err("役割は制御文字を含まない 1〜64 文字です".into());
            }
            cfg.cwd = cfg.cwd.canonicalize().map_err(|e| e.to_string())?;
            if plan.roster.insert(cfg.id.clone(), cfg.value()).is_some() {
                return Err("担当 ID が重複しています".into());
            }
            plan.additions.insert(cfg.id.clone(), cfg);
        }
        for item in items {
            let mut item = item.clone();
            let agent = item["agent"].as_str().ok_or("担当 ID が必要です")?;
            let cfg = plan.roster.get(agent).ok_or("候補にない担当です")?;
            if item.as_object().ok_or("タスクが不正です")?.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "id" | "title" | "text" | "stage" | "agent" | "depends" | "review"
                )
            }) || !item["stage"].is_string()
            {
                return Err("工程がないか未対応の計画項目です".into());
            }
            item["cwd"] = cfg["cwd"].clone();
            let task = Task::parse(&item)?;
            if [&task.title, &task.text, &task.review].iter().any(|s| {
                s.split('\n')
                    .any(|line| crate::backend::terminal_text(line) != line)
            }) {
                return Err("計画に制御文字があります".into());
            }
            plan.items.push(task);
        }
        if !items.is_empty()
            && plan
                .additions
                .keys()
                .any(|id| !plan.items.iter().any(|t| &t.agent == id))
        {
            return Err("タスクのない新規担当があります".into());
        }
        plan.validate(desk)?;
        Ok(Some(plan))
    }
}

impl Plan {
    // 既存のタスクには触れず全件検証し、依存先もこの計画内に限定する。
    fn validate(&self, desk: &Desk) -> Result<(Tasks, Manager), String> {
        if desk.manager.agents.len() + self.additions.len() > crate::agents::MAX_AGENTS {
            return Err("登録上限です".into());
        }
        let mut additions = Manager::default();
        for (id, cfg) in &self.additions {
            if desk.manager.agents.contains_key(id) {
                return Err("担当 ID が登録済みです".into());
            }
            additions.put(cfg.clone())?;
            if additions.agents[id].config.cwd != cfg.cwd {
                return Err("作業場所が変わりました".into());
            }
        }
        let mut pending = Tasks::default();
        for t in &self.items {
            if desk.tasks.rows.contains_key(&t.id) || pending.rows.contains_key(&t.id) {
                return Err(format!("タスク ID 重複: {}", t.id));
            }
            if self.additions.contains_key(&t.agent) {
                pending.put(t.value(), &additions)?;
            } else {
                self.check_config(t, desk)?;
                pending.put(t.value(), &desk.manager)?;
            }
        }
        Ok((pending, additions))
    }
    fn check_config(&self, t: &Task, desk: &Desk) -> Result<(), String> {
        let a = desk
            .manager
            .agents
            .get(&t.agent)
            .ok_or("担当がありません")?;
        if self.roster.get(&t.agent) != Some(&a.config.value()) || !eligible(&a.config) {
            return Err("担当設定が変わりました。再計画してください".into());
        }
        Tasks::check_owner(t, &t.agent, &desk.manager)
    }
    #[cfg(all(feature = "gui", target_os = "macos"))]
    pub(crate) fn fx_only(&self) -> bool {
        self.additions.values().all(|a| a.provider == Provider::Fx)
            && self
                .items
                .iter()
                .all(|t| self.roster[&t.agent]["provider"] == Provider::Fx.label())
    }
    pub fn first_new_agent(&self) -> Option<&str> {
        self.additions.keys().next().map(String::as_str)
    }
    pub fn has_tasks(&self) -> bool {
        !self.items.is_empty()
    }
    pub fn solo(&self) -> bool {
        self.items.is_empty() && self.additions.is_empty()
    }
    pub fn registered(&self) -> bool {
        self.group.is_some()
    }
    pub fn register(&mut self, session: &str, desk: &mut Desk) -> Result<(), String> {
        if self.solo() || self.registered() || self.session != session {
            return Err("登録対象を再確認してください".into());
        }
        let (mut pending, mut additions) = self.validate(desk)?;
        let group = format!(
            "{}-{}",
            self.items.first().map_or("agents", |t| t.id.as_str()),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_nanos()
        );
        for t in pending.rows.values_mut() {
            t.origin = Some((session.into(), group.clone()));
        }
        desk.manager.agents.append(&mut additions.agents);
        desk.tasks.rows.append(&mut pending.rows);
        if let Err(e) = desk.save() {
            for id in self.additions.keys() {
                desk.manager.agents.remove(id);
            }
            for t in &self.items {
                desk.tasks.rows.remove(&t.id);
            }
            return Err(format!("登録失敗: {e}"));
        }
        self.group = Some(group);
        Ok(())
    }
    pub fn proposals(&self, desk: &Desk) -> Result<Vec<ProposalSpec>, String> {
        self.items
            .iter()
            .filter(|t| t.stage == Stage::Implement && t.review.is_empty())
            .map(|t| desk.tasks.proposal(&t.id, &desk.manager))
            .collect()
    }
    pub fn linked(&mut self, proposal: &Proposal) {
        if self.group.is_some()
            && proposal
                .spec
                .origin
                .as_ref()
                .is_some_and(|(s, g)| s == &self.session && Some(g) == self.group.as_ref())
            && let Some(t) = self
                .items
                .iter_mut()
                .find(|t| t.value() == proposal.spec.scope)
        {
            t.review = proposal.review.name.clone();
        }
    }
    pub fn start_owners(&self, session: &str, desk: &mut Desk) -> Result<String, String> {
        self.check_registered(session, desk)?;
        let mut started = Vec::new();
        for t in &self.items {
            let a = desk.manager.agents.get_mut(&t.agent).ok_or("担当なし")?;
            if matches!(a.state, State::Offline | State::Failed) {
                a.start().map_err(|e| format!("{}: {e}", t.agent))?;
                started.push(t.agent.as_str());
            }
        }
        Ok(if started.is_empty() {
            "全担当が起動済みです".into()
        } else {
            format!("起動中: {} · 未送信", started.join(", "))
        })
    }
    pub fn first_task(&self) -> Option<&str> {
        self.items.first().map(|t| t.id.as_str())
    }
    fn check_registered(&self, session: &str, desk: &Desk) -> Result<(), String> {
        if !self.registered() || session != self.session {
            return Err("先に計画を登録してください".into());
        }
        for original in &self.items {
            let id = &original.id;
            let t = desk.tasks.rows.get(id).ok_or("タスクが削除されました")?;
            self.check_config(t, desk)?;
            if t.value() != original.value()
                || t.origin
                    .as_ref()
                    .is_none_or(|(s, g)| s != session || Some(g) != self.group.as_ref())
            {
                return Err("計画変更後は個別に実行してください".into());
            }
        }
        Ok(())
    }
    fn commands(&self, session: &str, desk: &Desk) -> Result<Vec<String>, String> {
        self.check_registered(session, desk)?;
        let mut commands = vec![];
        let mut seen = BTreeSet::new();
        for original in &self.items {
            let id = &original.id;
            let t = &desk.tasks.rows[id];
            if t.stage == Stage::Implement || !t.history.is_empty() {
                continue;
            }
            let op = match self.mode {
                Mode::Auto if Tasks::permit(t, &desk.manager).is_ok() => "queue",
                Mode::Team
                    if t.status == Status::Ready
                        && desk.manager.agents[&t.agent].state == State::Idle =>
                {
                    "run"
                }
                _ => continue,
            };
            if seen.insert(t.agent.clone()) {
                commands.push(format!("{op} {id}"));
            }
        }
        if commands.is_empty() {
            return Err("一括実行の対象なし · o 起動 / T → Enter で個別確認".into());
        }
        Ok(commands)
    }
    pub fn launch(&self, session: &str, desk: &mut Desk) -> Result<String, String> {
        let commands = self.commands(session, desk)?;
        let mut results = Vec::new();
        for cmd in commands {
            results.push(
                desk.tasks
                    .command(&cmd, &mut desk.manager)
                    .unwrap_or_else(|e| format!("{cmd}: {e}")),
            );
        }
        desk.save()
            .map_err(|e| format!("実行操作後の保存失敗: {e}"))?;
        Ok(results.join("\n"))
    }
    pub fn display(&self, desk: &Desk, autonomous: bool) -> String {
        if self.solo() {
            return format!(
                "単独対応の提案 · 元の依頼を Solo に戻します。送信は Enter で確定してください。\n\n{}",
                self.input
                    .lines()
                    .map(crate::backend::terminal_text)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        let mut rows = vec![];
        if !self.registered() && !self.additions.is_empty() {
            rows.push(format!(
                "新規担当 {} 名 · 起動なし · タスク {} 件",
                self.additions.len(),
                self.items.len()
            ));
            for cfg in self.additions.values() {
                rows.push(format!(
                    "+ {} · {} · {}\n{}\n{}",
                    cfg.id,
                    cfg.provider.label(),
                    cfg.role,
                    cfg.stages.join(" / "),
                    crate::backend::terminal_text(&cfg.cwd.to_string_lossy())
                ));
            }
        }
        if self.registered() && !autonomous {
            match self.commands(&self.session, desk) {
                Ok(cmds) => rows.push(format!("g の対象: {}", cmds.join(" / "))),
                Err(e) => rows.push(e),
            }
        }
        for original in &self.items {
            let id = &original.id;
            let agent = &original.agent;
            let state = if self.registered() {
                desk.tasks.rows.get(id).map_or("削除済み".into(), |t| {
                    if t.value() != original.value() {
                        "変更済み · :show で確認".into()
                    } else if desk.tasks.queued.contains_key(id) {
                        "予約中".into()
                    } else {
                        format!("{:?}", t.status)
                    }
                })
            } else {
                "未登録".into()
            };
            let provider = self.roster[agent]["provider"].as_str().unwrap_or_default();
            let connection = desk
                .manager
                .agents
                .get(agent)
                .map(|a| format!(" · {:?}", a.state))
                .unwrap_or_default();
            let mut text = format!(
                "{id} · {state} · {} → {agent} ({provider}{connection})\n{}\n{}\n{}",
                original.stage.label(),
                crate::backend::terminal_text(&original.cwd.to_string_lossy()),
                original.title,
                original.text
            );
            if !original.depends.is_empty() {
                text.push_str(&format!("\n依存: {}", original.depends.join(", ")));
            }
            if original.stage == Stage::Implement {
                if original.review.is_empty() {
                    text.push_str(if self.registered() {
                        "\nT → Enter → a で提案作成"
                    } else {
                        "\n登録時に作業場所へ未承認の提案を作成"
                    });
                } else {
                    text.push_str(&format!("\n提案: {}", original.review));
                }
            }
            rows.push(text);
        }
        rows.join("\n\n")
    }
    pub fn report(&self, desk: &Desk, session: &str) -> Result<String, String> {
        if self.session != session {
            return Err("親セッションが変更されました".into());
        }
        let group = self.group.as_ref().ok_or("未登録です")?;
        let first = self.items.first().ok_or("集約するタスクがありません")?;
        desk.tasks.aggregate(&first.id, |t| {
            t.origin
                .as_ref()
                .is_some_and(|(s, g)| s == session && g == group)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desk() -> Desk {
        let mut desk = Desk::default();
        for (id, provider) in [("dev", "fx"), ("reader", "Pi")] {
            desk.manager
                .put(
                    Config::parse(
                        &json!({"id":id,"provider":provider,"instructions":"private instructions"}),
                    )
                    .unwrap(),
                )
                .unwrap();
            desk.manager.agents.get_mut(id).unwrap().state = State::Idle;
        }
        desk
    }
    fn task(id: &str, owner: &str) -> Value {
        json!({"id":id,"title":"調査","agent":owner,"stage":"調査","text":"説明"})
    }
    fn parse(d: &Desk, mode: Mode, items: Vec<Value>) -> Result<Plan, String> {
        let (planning, prompt) = Planning::begin(mode, "parent", "依頼", d)?;
        assert!(!prompt.contains("private instructions"));
        planning
            .finish("parent", &json!({"tasks":items}).to_string(), d)?
            .ok_or("計画なし".into())
    }
    #[test]
    fn history_decodes_only_planning_envelopes() {
        let input = "  日本語\n依頼: \"引用\" \\ {\"x\":1}\n";
        for mode in [Mode::Auto, Mode::Team] {
            let (_, prompt) = Planning::begin(mode, "parent", input, &desk()).unwrap();
            assert_eq!(planning_input(&prompt).as_deref(), Some(input));
            assert_eq!(
                planning_input(
                    &prompt
                        .replace("\nモード: Team", "\nモード: Solo")
                        .replace("\nモード: Auto", "\nモード: Solo")
                ),
                None
            );
            assert_eq!(planning_input(&format!("{prompt}末尾")), None);
        }
        for text in [
            input,
            SKILL,
            "モード: Auto\n候補: []\n依頼: \"原文\"",
            r#"{"tasks":[]}"#,
        ] {
            assert_eq!(planning_input(text), None);
        }
    }

    #[test]
    fn proposed_agents_are_checked_before_registration() {
        let mut d = Desk::default();
        let propose = |d: &Desk, value: Value| {
            Planning::begin(Mode::Team, "parent", "調査", d)?
                .0
                .finish("parent", &value.to_string(), d)?
                .ok_or("計画なし".to_string())
        };
        let a = json!({"id":"inspect","provider":"Pi","role":"構成調査"});
        let t = task("scan", "inspect");
        let mut plan = propose(&d, json!({"agents":[a],"tasks":[t]})).unwrap();
        assert!(plan.display(&d, false).contains("構成調査"));
        assert!(d.manager.agents.is_empty());
        assert!(!propose(&d, json!({"agents":[a]})).unwrap().has_tasks());
        for (key, bad) in [
            ("cwd", json!(".")),
            ("model", json!("x")),
            ("auto_start", json!(true)),
            ("instructions", json!("hidden")),
            ("features", json!([])),
            ("role", json!("a\nb")),
            ("provider", json!("missing")),
            ("id", json!("x/y")),
        ] {
            let mut b = a.clone();
            b["id"] = json!("other");
            b[key] = bad;
            assert!(propose(&d, json!({"agents":[a,b]})).is_err());
        }
        assert!(propose(&d, json!({"agents":[a,a]})).is_err());
        assert!(propose(&d, json!({"agents":[a],"tasks":[task("x","unknown")]})).is_err());
        let mut imp = t.clone();
        imp["stage"] = json!("実装");
        assert!(propose(&d, json!({"agents":[a],"tasks":[imp]})).is_err());
        let many = (0..9)
            .map(|i| json!({"id":format!("a{i}"),"provider":"Pi","role":"調査"}))
            .collect::<Vec<_>>();
        assert!(propose(&d, json!({"agents":many})).is_err());
        d.manager
            .put(Config::parse(&json!({"id":"inspect","provider":"fx"})).unwrap())
            .unwrap();
        assert!(plan.register("parent", &mut d).is_err());
        assert_eq!(d.manager.agents["inspect"].config.provider, Provider::Fx);
        assert!(d.tasks.rows.is_empty());
        let b = json!({"id":"extra","provider":"Pi","role":"検証"});
        let mut next = task("check", "extra");
        next["depends"] = json!(["scan"]);
        assert!(propose(&d, json!({"agents":[b],"tasks":[t,next]})).is_ok());
    }

    #[test]
    fn invalid_plans_never_partially_register() {
        let mut d = desk();
        let a = task("a", "dev");
        for (key, bad) in [
            ("agent", json!("unknown")),
            ("stage", json!("実装")),
            ("depends", json!(["b"])),
            ("cwd", json!("/")),
            ("parent", json!("a")),
            ("text", json!("x\u{1b}")),
            ("id", json!("a")),
        ] {
            let mut b = task("b", "reader");
            b[key] = bad;
            assert!(parse(&d, Mode::Team, vec![a.clone(), b]).is_err());
        }
        assert!(
            parse(
                &d,
                Mode::Team,
                (0..9).map(|i| task(&format!("t{i}"), "dev")).collect()
            )
            .is_err()
        );
        let mut plan = parse(&d, Mode::Team, vec![a]).unwrap();
        assert!(plan.launch("parent", &mut d).is_err());
        assert!(plan.register("other", &mut d).is_err());
        d.manager
            .agents
            .get_mut("dev")
            .unwrap()
            .config
            .instructions
            .clear();
        assert!(plan.register("parent", &mut d).is_err());
        assert!(d.tasks.rows.is_empty());
    }
    #[test]
    fn auto_requires_fresh_independent_agents_and_bound_session() {
        for (items, valid) in [
            (vec![task("a", "dev")], true),
            (vec![task("a", "reader")], false),
            (vec![task("a", "dev"), task("b", "dev")], false),
            (
                vec![json!({"id":"a","agent":"dev","stage":"実装","title":"作業","text":"変更"})],
                false,
            ),
        ] {
            let mut d = desk();
            for a in d.manager.agents.values_mut() {
                a.session = a.config.id.clone();
            }
            let mut p = parse(&d, Mode::Auto, items).unwrap();
            d.tasks = p.validate(&d).unwrap().0;
            p.group = Some("group".into());
            for t in d.tasks.rows.values_mut() {
                t.origin = Some(("parent".into(), "group".into()));
            }
            assert!(p.preview_run("other", &d).is_err());
            let result = p.preview_run("parent", &d);
            assert_eq!(result.is_ok(), valid);
            if let Ok(mut run) = result {
                run.paused = true;
                assert!(!run.tick(&p, "parent", &mut d).unwrap());
                d.manager.agents.get_mut("dev").unwrap().generation += 1;
                assert!(run.tick(&p, "parent", &mut d).is_err());
                assert_eq!(d.manager.agents["dev"].turn, 0);
            }
        }
    }
    #[test]
    fn batch_respects_auto_scope_dependencies_and_implementation_gate() {
        let mut d = desk();
        let mut imp = task("code", "dev");
        imp["stage"] = json!("実装");
        let mut next = task("next", "reader");
        next["depends"] = json!(["scan"]);
        let mut p = parse(&d, Mode::Auto, vec![task("scan", "dev"), next, imp]).unwrap();
        d.tasks = p.validate(&d).unwrap().0;
        p.group = Some("group".into());
        for t in d.tasks.rows.values_mut() {
            t.origin = Some(("parent".into(), "group".into()));
        }
        assert!(d.tasks.queued.is_empty());
        assert_eq!(p.commands("parent", &d).unwrap(), ["queue next"]);
        assert!(p.commands("other", &d).is_err());
        p.mode = Mode::Team;
        assert_eq!(p.commands("parent", &d).unwrap(), ["run scan"]);
        let scan = d.tasks.rows.get_mut("scan").unwrap();
        scan.status = Status::Done;
        scan.history.push(json!({"output":"verified result"}));
        d.tasks
            .rows
            .get_mut("next")
            .unwrap()
            .history
            .push(json!({"output":"not approved"}));
        d.tasks = Tasks::restore(d.tasks.snapshot()).unwrap();
        assert_eq!(d.tasks.rows["next"].status, Status::Ready);
        assert!(d.tasks.collect("scan", "other").is_err());
        let report = p.report(&d, "parent").unwrap();
        assert!(report.contains("verified result") && !report.contains("not approved"));
        assert!(p.commands("parent", &d).is_err());
        assert!(d.tasks.queued.is_empty());
    }
}
