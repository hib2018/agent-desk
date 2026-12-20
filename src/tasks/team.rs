use super::*;
use crate::agents::{Config, Desk};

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
    mode: Mode,
    session: String,
    roster: BTreeMap<String, Value>,
}

pub struct Plan {
    pub mode: Mode,
    group: Option<String>,
    session: String,
    items: Vec<Task>,
    roster: BTreeMap<String, Value>,
}

fn eligible(cfg: &Config) -> bool {
    cfg.allows("tasks") && cfg.allows("delegate")
}

impl Planning {
    pub fn begin(
        mode: Mode,
        session: &str,
        text: &str,
        desk: &Desk,
    ) -> Result<(Self, String), String> {
        if mode == Mode::Solo || session.is_empty() {
            return Err("親セッションが必要です".into());
        }
        let mut roster = BTreeMap::new();
        let mut candidates = vec![];
        for (id, a) in &desk.manager.agents {
            if !eligible(&a.config) {
                continue;
            }
            roster.insert(id.clone(), a.config.value());
            // 親に渡す情報は担当選びに必要な項目に限り、個別指示やパスは送らない。
            candidates.push(json!({"id":id,"provider":a.config.provider.label(),"role":a.config.role,"stages":a.config.stages,"state":format!("{:?}",a.state)}));
        }
        if candidates.is_empty() && mode == Mode::Team {
            return Err("A で tasks・delegate が有効な担当を追加してください".into());
        }
        let skill = include_str!("../../skills/agent-desk-team/SKILL.md");
        let prompt = format!(
            "{skill}\nモード: {mode:?}\n候補: {}\n依頼: {}",
            Value::Array(candidates),
            json!(text)
        );
        Ok((
            Self {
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
        let items = envelope["tasks"]
            .as_array()
            .filter(|v| {
                (1..=8).contains(&v.len()) && envelope.as_object().is_some_and(|o| o.len() == 1)
            })
            .ok_or("tasks 1〜8 件のみ指定できます")?;
        let mut plan = Plan {
            mode: self.mode,
            group: None,
            session: self.session,
            items: vec![],
            roster: self.roster,
        };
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
        plan.validate(desk)?;
        Ok(Some(plan))
    }
}

impl Plan {
    // 既存のタスクには触れず全件検証し、依存先もこの計画内に限定する。
    fn validate(&self, desk: &Desk) -> Result<Tasks, String> {
        let mut pending = Tasks::default();
        for t in &self.items {
            if desk.tasks.rows.contains_key(&t.id) || pending.rows.contains_key(&t.id) {
                return Err(format!("タスク ID 重複: {}", t.id));
            }
            self.check_config(t, desk)?;
            pending.put(t.value(), &desk.manager)?;
        }
        Ok(pending)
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
    pub fn registered(&self) -> bool {
        self.group.is_some()
    }
    pub fn register(&mut self, session: &str, desk: &mut Desk) -> Result<(), String> {
        if self.registered() || self.session != session {
            return Err("登録対象を再確認してください".into());
        }
        let mut pending = self.validate(desk)?;
        let group = format!(
            "{}-{}",
            self.first(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_nanos()
        );
        for t in pending.rows.values_mut() {
            t.origin = Some((session.into(), group.clone()));
        }
        desk.tasks.rows.append(&mut pending.rows);
        if let Err(e) = desk.save() {
            for t in &self.items {
                desk.tasks.rows.remove(&t.id);
            }
            return Err(format!("登録失敗: {e}"));
        }
        self.group = Some(group);
        Ok(())
    }
    fn commands(&self, session: &str, desk: &Desk) -> Result<Vec<String>, String> {
        if !self.registered() || session != self.session {
            return Err("先に計画を登録してください".into());
        }
        let mut commands = vec![];
        let mut seen = BTreeSet::new();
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
            return Err("対象なし · 担当の起動・依存・実装承認を確認".into());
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
    pub fn display(&self, desk: &Desk) -> String {
        let mut rows = vec![];
        if self.registered() {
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
            let mut text = format!(
                "{id} · {state} · {} → {agent} ({provider})\n{}\n{}\n{}",
                original.stage.label(),
                crate::backend::terminal_text(&original.cwd.to_string_lossy()),
                original.title,
                original.text
            );
            if !original.depends.is_empty() {
                text.push_str(&format!("\n依存: {}", original.depends.join(", ")));
            }
            if original.stage == Stage::Implement {
                text.push_str(&format!("\n個別承認が必要: {}", original.review));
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
        desk.tasks.aggregate(self.first(), |t| {
            t.origin
                .as_ref()
                .is_some_and(|(s, g)| s == session && g == group)
        })
    }
    fn first(&self) -> &str {
        &self.items[0].id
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
    fn batch_respects_auto_scope_dependencies_and_implementation_gate() {
        let mut d = desk();
        let mut imp = task("code", "dev");
        imp["stage"] = json!("実装");
        let mut next = task("next", "reader");
        next["depends"] = json!(["scan"]);
        let mut p = parse(&d, Mode::Auto, vec![task("scan", "dev"), next, imp]).unwrap();
        d.tasks = p.validate(&d).unwrap();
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
