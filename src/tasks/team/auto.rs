use super::*;
use crate::agents::lease_root;

const RESULT: &str = "AUTO_RESULT: 最終回答は JSON 一つのみ。成功時は {\"ok\":true,\"summary\":\"実施内容・検証結果\"}、失敗・未確認・要判断時は ok を false とし理由を記載してください。\n";

// 承認は一計画・各担当の次の一ターンだけに限定し、復元しない。
pub struct Run {
    group: String,
    tickets: BTreeMap<String, Approval>,
    sent: BTreeSet<String>,
    done: BTreeSet<String>,
    pub paused: bool,
}

fn passed(output: &Value) -> bool {
    let Some(v) = output
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return false;
    };
    v.as_object().is_some_and(|o| o.len() == 2)
        && v["ok"] == true
        && v["summary"].as_str().is_some_and(|s| !s.trim().is_empty())
}

fn ticket(t: &Task, m: &Manager) -> Result<Approval, String> {
    if t.stage == Stage::Implement {
        return Tasks::implementation(t, m, RESULT);
    }
    let a = &m.agents[&t.agent];
    let text = format!("{RESULT}{}", Tasks::read_request(t));
    let scope = json!({"task":t.value(),"config":a.config.value(),"session":a.session,"turn":a.turn+1,"generation":a.generation,"prompt":a.config.prompt(&text)});
    Ok(Approval {
        id: t.id.clone(),
        text,
        scope,
    })
}

impl Plan {
    pub fn batch(&self, session: &str, desk: &Desk) -> Result<Vec<ProposalSpec>, String> {
        self.check_registered(session, desk)?;
        if self.mode != Mode::Auto || self.items.is_empty() {
            return Err("Auto の登録済み計画が必要です".into());
        }
        let mut owners = BTreeSet::new();
        let mut specs = vec![];
        for original in &self.items {
            let t = &desk.tasks.rows[&original.id];
            let a = &desk.manager.agents[&t.agent];
            if a.config.provider != Provider::Fx || !owners.insert(&t.agent) {
                return Err("自律実行は fx 1 名につき 1 件です".into());
            }
            if a.state != State::Idle || a.session.is_empty() || a.turn == u64::MAX {
                return Err(format!("{}: o で起動し Idle を確認してください", t.agent));
            }
            if !t.history.is_empty()
                || !matches!(t.status, Status::Ready | Status::Blocked)
                || desk.tasks.queued.contains_key(&t.id)
            {
                return Err(format!("{}: 未実行の計画のみ対象です。T で個別確認", t.id));
            }
            if t.stage == Stage::Implement {
                if !self.items.iter().any(|v| {
                    v.stage == Stage::Verify && v.cwd == t.cwd && v.depends == [t.id.as_str()]
                }) {
                    return Err(format!(
                        "{}: 同じ場所でこの実装だけに依存する別担当の検証が必要です",
                        t.id
                    ));
                }
                if t.review.is_empty() {
                    return Err(format!("{}: T → Enter → a で提案を作成してください", t.id));
                }
                if t.review.starts_with("review.task-")
                    && Review::reopen(&t.cwd, &t.review).is_err()
                {
                    specs.push(desk.tasks.proposal(&t.id, &desk.manager)?);
                } else {
                    ticket(t, &desk.manager)?;
                }
            }
        }
        Ok(specs)
    }
    pub fn preview_run(&self, session: &str, desk: &Desk) -> Result<Run, String> {
        if !self.batch(session, desk)?.is_empty() {
            return Err("未承認の提案があります".into());
        }
        let mut tickets = BTreeMap::new();
        for t in &self.items {
            tickets.insert(
                t.id.clone(),
                ticket(&desk.tasks.rows[&t.id], &desk.manager)?,
            );
        }
        Ok(Run {
            group: self.group.clone().ok_or("未登録です")?,
            tickets,
            sent: BTreeSet::new(),
            done: BTreeSet::new(),
            paused: false,
        })
    }
}

impl Run {
    pub fn display(&self) -> String {
        self.tickets
            .values()
            .map(|p| {
                format!(
                    "{} → {} · {} #{}\n{}\n{}",
                    p.id,
                    p.scope["task"]["agent"],
                    p.scope["session"],
                    p.scope["turn"],
                    p.scope["task"]["cwd"],
                    p.scope["prompt"].as_str().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }
    pub fn cancel(&self, desk: &mut Desk) -> Result<(), String> {
        let mut errors = vec![];
        for id in &self.sent {
            let Some(t) = desk.tasks.rows.get(id) else {
                continue;
            };
            if t.status == Status::Running
                && let Some(a) = desk.manager.agents.get_mut(&t.agent)
                && self.tickets[id].scope["turn"] == a.turn
                && self.tickets[id].scope["generation"] == a.generation
                && let Err(e) = a.cancel()
            {
                errors.push(e);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join(" / "))
        }
    }
    pub fn tick(&mut self, plan: &Plan, session: &str, desk: &mut Desk) -> Result<bool, String> {
        plan.check_registered(session, desk)?;
        if plan.group.as_ref() != Some(&self.group) {
            return Err("計画が変更されました".into());
        }
        let mut finish = vec![];
        for original in &plan.items {
            let id = &original.id;
            let t = &desk.tasks.rows[id];
            let a = &desk.manager.agents[&t.agent];
            let proof = &self.tickets.get(id).ok_or("計画が変わりました")?.scope;
            let sent = self.sent.contains(id);
            if proof["task"] != t.value()
                || proof["generation"] != a.generation
                || proof["session"] != a.session
                || proof["turn"].as_u64() != a.turn.checked_add(u64::from(!sent))
                || t.history.len() != usize::from(sent)
            {
                return Err(format!("{id}: 接続・履歴が変更されました"));
            }
            match t.status {
                Status::Done if self.done.contains(id) => {}
                Status::Running
                    if sent && matches!(a.state, State::Running | State::WaitingForPermission) => {}
                Status::Ready | Status::Blocked if !sent && a.state == State::Idle => {}
                Status::Review if sent && a.state == State::WaitingForReview => {
                    if !passed(&t.history[0]["output"]) {
                        return Err(format!("{id}: 失敗または結果形式不正 · T で確認"));
                    }
                    if t.stage != Stage::Implement {
                        finish.push(id.clone());
                    }
                }
                _ => return Err(format!("{id}: {:?} · T で確認", t.status)),
            }
        }
        if self.paused || desk.waiting() > 0 {
            return Ok(false);
        }
        for id in finish {
            let deps = desk.tasks.rows[&id].depends.clone();
            for dep in deps {
                if desk.tasks.rows[&dep].status == Status::Review {
                    desk.tasks
                        .command(&format!("done {dep} 独立検証:{id}"), &mut desk.manager)?;
                    self.done.insert(dep);
                }
            }
            desk.tasks
                .command(&format!("done {id} 構造化成功報告"), &mut desk.manager)?;
            self.done.insert(id);
            desk.save()?;
        }
        if self.done.len() == self.tickets.len() {
            return Ok(true);
        }
        // 実装を Done にする前に、対になる検証だけを同じ作業場所で実行する。
        for verify in [true, false] {
            for original in &plan.items {
                let id = &original.id;
                let t = &desk.tasks.rows[id];
                if self.sent.contains(id) || (t.stage == Stage::Verify) != verify {
                    continue;
                }
                let pair = verify
                    && t.depends.len() == 1
                    && desk.tasks.rows.get(&t.depends[0]).is_some_and(|d| {
                        d.stage == Stage::Implement && d.cwd == t.cwd && d.status == Status::Review
                    });
                if t.status != Status::Ready && !pair {
                    continue;
                }
                if desk
                    .manager
                    .agents
                    .values()
                    .filter(|a| a.chat.active)
                    .count()
                    >= desk.manager.limit
                {
                    return Ok(false);
                }
                let root = lease_root(&t.cwd);
                if desk
                    .manager
                    .agents
                    .values()
                    .any(|a| a.chat.active && lease_root(&a.config.cwd) == root)
                {
                    continue;
                }
                if !pair
                    && plan.items.iter().any(|d| {
                        d.stage == Stage::Implement
                            && desk.tasks.rows[&d.id].status == Status::Review
                            && lease_root(&d.cwd) == root
                    })
                {
                    continue;
                }
                desk.tasks.delegation(t, &t.agent)?;
                let current = ticket(t, &desk.manager)?;
                if current != self.tickets[id] {
                    return Err(format!("{id}: 承認内容が変更されました"));
                }
                let proof = if t.stage == Stage::Implement {
                    current.scope
                } else {
                    Value::Null
                };
                desk.tasks.approved.remove(id);
                desk.tasks
                    .dispatch(id, &mut desk.manager, current.text, proof)?;
                self.sent.insert(id.clone());
                desk.tasks.rows.get_mut(id).unwrap().history[0]["auto_group"] = json!(self.group);
                desk.save()?;
            }
        }
        Ok(false)
    }
}

#[test]
fn only_structured_success_advances() {
    assert!(passed(&json!(r#"{"ok":true,"summary":"確認済み"}"#)));
    for text in [
        "OK",
        r#"{"ok":true}"#,
        r#"{"ok":false,"summary":"失敗"}"#,
        r#"{"ok":true,"summary":" "}"#,
        r#"{"ok":true,"summary":"ok","run":"other"}"#,
    ] {
        assert!(!passed(&json!(text)));
    }
}
