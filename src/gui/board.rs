use crate::{
    agents::{Agent, Desk, State},
    backend::{PermissionRequest, Provider, terminal_text},
    tasks::{Approval, Proposal, Status},
    workflow::Stage,
};
use std::{collections::BTreeMap, fmt::Write as _};

#[derive(Default)]
pub(super) struct Board {
    agent: Option<String>,
    task: Option<String>,
    detail: AgentDetail,
    confirmation: Option<Confirmation>,
    confirmation_id: u64,
    answered: BTreeMap<String, u64>,
}

#[derive(Default)]
enum AgentDetail {
    #[default]
    Summary,
    History,
    Log,
    Diff,
}

enum Confirmation {
    Proposal { item: Proposal, scope: String },
    Approval { id: String, item: Approval },
}

#[derive(Clone)]
pub(super) enum Action {
    SelectAgent(String),
    SelectTask(String),
    History(String),
    Log(String),
    Diff(String),
    Back,
    Start(String),
    Stop(String),
    Cancel(String),
    Answer(Permission, Option<usize>),
    Review(String),
    Confirm(u64),
    Run(String),
    Complete(String),
}

#[derive(Clone)]
pub(super) struct Permission {
    id: String,
    cwd: std::path::PathBuf,
    generation: u64,
    turn: u64,
    serial: u64,
    request: PermissionRequest,
}

impl Action {
    fn allowed_while_locked(&self) -> bool {
        matches!(
            self,
            Self::SelectAgent(_)
                | Self::SelectTask(_)
                | Self::History(_)
                | Self::Log(_)
                | Self::Diff(_)
                | Self::Back
                | Self::Cancel(_)
                | Self::Answer(..)
        )
    }
}

impl Board {
    fn permission(&self, id: &str, agent: &Agent) -> Option<Permission> {
        if agent.config.provider != Provider::Fx || agent.state != State::WaitingForPermission {
            return None;
        }
        Some(Permission {
            id: id.into(),
            cwd: agent.config.cwd.clone(),
            generation: agent.generation,
            turn: agent.turn,
            serial: self.answered.get(id).copied().unwrap_or(0),
            request: agent.pending.clone()?,
        })
    }

    fn validate_permission(
        &self,
        desk: &Desk,
        clicked: &Permission,
        choice: Option<usize>,
    ) -> Result<(), String> {
        let current = desk
            .manager
            .agents
            .get(&clicked.id)
            .and_then(|agent| self.permission(&clicked.id, agent));
        if !current.is_some_and(|p| {
            p.cwd == clicked.cwd
                && p.generation == clicked.generation
                && p.turn == clicked.turn
                && p.serial == clicked.serial
                && p.request.description == clicked.request.description
                && p.request.options == clicked.request.options
        }) {
            return Err("権限要求が変わりました。表示を確認してください".into());
        }
        if choice.is_some_and(|index| index >= clicked.request.options.len()) {
            return Err("選択肢が不正です".into());
        }
        Ok(())
    }

    pub fn view(&self, desk: &Desk, locked: bool) -> (String, Vec<(String, Action)>) {
        let mut text = String::from("エージェントとタスク\n");
        let mut actions = Vec::new();
        let mut button = |label: String, action: Action| {
            if !locked || action.allowed_while_locked() {
                actions.push((terminal_text(&label), action));
            }
        };
        if locked {
            text.push_str("自律実行中 · 閲覧、権限応答、中止のみ\n");
        }
        let selected = self
            .agent
            .as_deref()
            .and_then(|id| desk.manager.agents.get_key_value(id))
            .or_else(|| desk.manager.agents.first_key_value());
        for (id, agent) in &desk.manager.agents {
            let label = format!(
                "{id} · {} · {:?}",
                agent.config.provider.label(),
                agent.state
            );
            let marker = if selected.is_some_and(|(selected, _)| selected == id) {
                "›"
            } else {
                " "
            };
            let _ = writeln!(text, "{marker} {label}");
            button(label, Action::SelectAgent(id.clone()));
            if let Some(request) = &agent.pending {
                let _ = writeln!(
                    text,
                    "権限確認 · {id}\n{}\n{}",
                    agent.config.cwd.display(),
                    request.display()
                );
                if let Some(permission) = self.permission(id, agent) {
                    for (i, (_, option)) in request.options.iter().enumerate() {
                        button(
                            format!("{id} · {}: {option}", i + 1),
                            Action::Answer(permission.clone(), Some(i)),
                        );
                    }
                    button(
                        format!("{id} · 許可せず中止"),
                        Action::Answer(permission, None),
                    );
                }
            }
        }
        if let Some((id, agent)) = selected {
            let _ = writeln!(
                text,
                "\n選択: {id} · {}\n{}\n{}",
                agent.model,
                agent.config.cwd.display(),
                agent.last
            );
            button(format!("{id} · 会話"), Action::History(id.clone()));
            button(format!("{id} · ログ"), Action::Log(id.clone()));
            button(format!("{id} · 差分"), Action::Diff(id.clone()));
            match self.detail {
                AgentDetail::Summary => {}
                AgentDetail::History => {
                    text.push_str("会話 · 最新10件（各4000文字まで）\n");
                    for msg in agent.chat.messages.iter().rev().take(10).rev() {
                        let _ = writeln!(
                            text,
                            "{}\n{}",
                            if msg.role == crate::Role::User {
                                "User"
                            } else {
                                "fx"
                            },
                            msg.text.chars().take(4000).collect::<String>()
                        );
                    }
                    button("概要に戻る".into(), Action::Back);
                }
                AgentDetail::Log => {
                    text.push_str("ログ\n");
                    if agent.chat.notices.is_empty() && agent.chat.tools.is_empty() {
                        text.push_str("通知・ツール記録なし\n");
                    }
                    for notice in &agent.chat.notices {
                        let _ = writeln!(text, "{notice}");
                    }
                    for tool in &agent.chat.tools {
                        let _ = writeln!(
                            text,
                            "{} · {}",
                            tool.status.as_deref().unwrap_or("—"),
                            tool.description()
                        );
                    }
                    button("概要に戻る".into(), Action::Back);
                }
                AgentDetail::Diff => {
                    let _ = writeln!(
                        text,
                        "差分\n{}",
                        if agent.diff.is_empty() {
                            "差分なし"
                        } else {
                            &agent.diff
                        }
                    );
                    button("概要に戻る".into(), Action::Back);
                }
            }
            if agent.config.provider == Provider::Fx {
                match agent.state {
                    State::Offline | State::Failed => {
                        button(format!("{id} · 起動"), Action::Start(id.clone()))
                    }
                    State::Stopping => {}
                    _ => button(format!("{id} · 停止"), Action::Stop(id.clone())),
                }
                if matches!(agent.state, State::Running | State::WaitingForPermission) {
                    button(format!("{id} · ターン中止"), Action::Cancel(id.clone()));
                }
            }
        }
        text.push_str("\nタスク\n");
        for task in desk.tasks.board() {
            let label = format!(
                "{} · {:?} · {} · {}",
                task.id, task.status, task.title, task.agent
            );
            let _ = writeln!(text, "{label}");
            button(label, Action::SelectTask(task.id.clone()));
            if self.task.as_deref() == Some(&task.id) {
                if let Ok(detail) = desk.tasks.detail(&task.id) {
                    let _ = writeln!(text, "\n{detail}");
                }
                if self.confirmation.is_none() && fx(desk, &task.agent).is_ok() {
                    match task.status {
                        Status::Ready => {
                            if task.stage == Stage::Implement {
                                button(
                                    format!("{} · 提案・実装確認", task.id),
                                    Action::Review(task.id.clone()),
                                );
                            }
                            button(format!("{} · 実行", task.id), Action::Run(task.id.clone()));
                        }
                        Status::Review => button(
                            format!("{} · 完了", task.id),
                            Action::Complete(task.id.clone()),
                        ),
                        _ => {}
                    }
                }
            }
        }
        if let Some(confirmation) = &self.confirmation {
            let (label, detail) = match confirmation {
                Confirmation::Proposal { item, .. } => {
                    ("提案を承認して保存（未送信）", item.display())
                }
                Confirmation::Approval { item, .. } => ("実装内容を承認（未送信）", item.display()),
            };
            let _ = writeln!(
                text,
                "\n{label}\n{}",
                detail
                    .split_once('\n')
                    .map_or(detail.as_str(), |(_, body)| body)
            );
            button(label.into(), Action::Confirm(self.confirmation_id));
            button("確認を閉じる".into(), Action::Back);
        }
        (
            text.split('\n')
                .map(terminal_text)
                .collect::<Vec<_>>()
                .join("\n"),
            actions,
        )
    }

    pub fn apply(
        &mut self,
        desk: &mut Desk,
        action: Action,
        locked: bool,
    ) -> Result<String, String> {
        if locked && !action.allowed_while_locked() {
            return Err("自律実行中はその操作を実行できません".into());
        }
        match action {
            Action::SelectAgent(ref id)
            | Action::History(ref id)
            | Action::Log(ref id)
            | Action::Diff(ref id) => {
                if !desk.manager.agents.contains_key(id) {
                    return Err("担当がありません".into());
                }
                self.agent = Some(id.clone());
                self.task = None;
                self.confirmation = None;
                self.detail = match action {
                    Action::History(_) => AgentDetail::History,
                    Action::Log(_) => AgentDetail::Log,
                    Action::Diff(_) => AgentDetail::Diff,
                    _ => AgentDetail::Summary,
                };
            }
            Action::SelectTask(id) => {
                self.agent = Some(desk.tasks.owner(&id)?.to_owned());
                self.task = Some(id);
                self.detail = AgentDetail::Summary;
                self.confirmation = None;
            }
            Action::Back => {
                if self.confirmation.take().is_none() {
                    self.detail = AgentDetail::Summary;
                }
            }
            Action::Start(id) => {
                fx(desk, &id)?;
                desk.manager.agents.get_mut(&id).unwrap().start()?;
                return Ok(format!("{id} 起動中"));
            }
            Action::Stop(id) => {
                fx(desk, &id)?;
                desk.manager.agents.get_mut(&id).unwrap().stop(false);
                return Ok(format!("{id} 停止を要求しました"));
            }
            Action::Cancel(id) => {
                fx(desk, &id)?;
                desk.manager.agents.get_mut(&id).unwrap().cancel()?;
                return Ok(format!("{id} 中止を要求しました"));
            }
            Action::Answer(permission, choice) => {
                self.validate_permission(desk, &permission, choice)?;
                desk.manager
                    .agents
                    .get_mut(&permission.id)
                    .unwrap()
                    .answer(choice)?;
                // 同じターン中に同文の権限確認が再び届いても、古いボタンは再使用できない。
                *self.answered.entry(permission.id).or_default() += 1;
                return Ok("権限確認に応答しました".into());
            }
            Action::Review(id) => self.review(desk, id)?,
            Action::Confirm(id) => return self.confirm(desk, id),
            Action::Run(id) => return self.task_command(desk, &id, "run"),
            Action::Complete(id) => return self.task_command(desk, &id, "done"),
        }
        Ok(String::new())
    }

    fn review(&mut self, desk: &mut Desk, id: String) -> Result<(), String> {
        let owner = desk.tasks.owner(&id)?.to_owned();
        fx(desk, &owner)?;
        desk.tasks.ready_to_review(&id, &desk.manager)?;
        self.confirmation = None;
        let confirmation = match desk.tasks.preview(&id, &desk.manager) {
            Ok(item) => Confirmation::Approval {
                id: id.clone(),
                item,
            },
            Err(_) => {
                let item = desk.tasks.proposal(&id, &desk.manager)?.prepare()?;
                desk.tasks.link_proposal(&item)?;
                desk.save()?;
                let scope = desk.tasks.draft(&id)?;
                Confirmation::Proposal { item, scope }
            }
        };
        self.agent = Some(owner);
        self.task = Some(id);
        self.confirmation_id += 1;
        self.confirmation = Some(confirmation);
        Ok(())
    }

    fn confirm(&mut self, desk: &mut Desk, id: u64) -> Result<String, String> {
        if id != self.confirmation_id {
            return Err("確認内容が変わりました".into());
        }
        let confirmation = self.confirmation.take().ok_or("確認内容がありません")?;
        match confirmation {
            Confirmation::Proposal { item, scope } => {
                let id = item.id();
                fx(desk, desk.tasks.owner(id)?)?;
                desk.tasks.ready_to_review(id, &desk.manager)?;
                if desk.tasks.draft(id)? != scope {
                    return Err("タスクが変わりました。提案を開き直してください".into());
                }
                item.save_approved()?;
                Ok("提案を保存しました · 実装内容を確認してください（未送信）".into())
            }
            Confirmation::Approval { id, item } => {
                fx(desk, desk.tasks.owner(&id)?)?;
                if desk.tasks.preview(&id, &desk.manager)? != item {
                    return Err("実装範囲または接続が変わりました。再確認してください".into());
                }
                desk.tasks.approve(item);
                Ok("実装範囲を承認しました（未送信）".into())
            }
        }
    }

    fn task_command(&mut self, desk: &mut Desk, id: &str, op: &str) -> Result<String, String> {
        fx(desk, desk.tasks.owner(id)?)?;
        if self.confirmation.is_some() {
            return Err("先に確認を終了してください".into());
        }
        let status = desk.tasks.quick_command(op, id, &mut desk.manager)?;
        desk.save().map_err(|e| format!("操作後の保存失敗: {e}"))?;
        Ok(status)
    }
}

fn fx<'a>(desk: &'a Desk, id: &str) -> Result<&'a Agent, String> {
    desk.manager
        .agents
        .get(id)
        .filter(|agent| agent.config.provider == Provider::Fx)
        .ok_or_else(|| "この画面で操作できるのは fx のみです".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agents::Config, tasks::Tasks};
    use serde_json::json;

    fn desk() -> Desk {
        let mut desk = Desk::default();
        for (id, provider) in [("agent-fx", Provider::Fx), ("agent-pi", Provider::Pi)] {
            desk.manager
                .put(Config {
                    id: id.into(),
                    provider,
                    cwd: std::env::temp_dir(),
                    ..Config::default()
                })
                .unwrap();
        }
        let agent = desk.manager.agents.get_mut("agent-fx").unwrap();
        agent.state = State::WaitingForPermission;
        agent.generation = 4;
        agent.turn = 7;
        agent.pending = Some(PermissionRequest {
            description: "操作の確認".into(),
            options: vec![("0".into(), "今回だけ許可".into())],
        });
        desk.tasks = Tasks::restore(json!([{
            "task": {"id":"inspect", "title":"調査", "text":"確認する", "agent":"agent-pi", "cwd":"."},
            "status":"Ready", "history":[]
        }])).unwrap();
        desk
    }

    #[test]
    fn lock_preserves_inspection_permission_and_cancel_but_rejects_mutations() {
        let mut board = Board::default();
        let mut desk = desk();
        let (text, actions) = board.view(&desk, true);
        assert!(text.contains(&format!(
            "権限確認 · agent-fx\n{}\n操作の確認",
            desk.manager.agents["agent-fx"].config.cwd.display()
        )));
        assert!(
            actions
                .iter()
                .any(|(_, a)| matches!(a, Action::Answer(_, Some(0))))
        );
        assert!(
            actions
                .iter()
                .any(|(_, a)| matches!(a, Action::Cancel(id) if id == "agent-fx"))
        );
        assert!(actions.iter().all(|(_, a)| a.allowed_while_locked()));
        board
            .apply(&mut desk, Action::Log("agent-fx".into()), true)
            .unwrap();
        assert!(board.view(&desk, true).0.contains("通知・ツール記録なし"));
        board
            .apply(&mut desk, Action::SelectTask("inspect".into()), true)
            .unwrap();
        assert!(board.view(&desk, true).0.contains("確認する"));
        for action in [
            Action::Start("agent-fx".into()),
            Action::Stop("agent-fx".into()),
            Action::Review("inspect".into()),
            Action::Confirm(0),
            Action::Run("inspect".into()),
            Action::Complete("inspect".into()),
        ] {
            assert!(
                board
                    .apply(&mut desk, action, true)
                    .unwrap_err()
                    .contains("自律実行中")
            );
        }
    }

    #[test]
    fn permission_actions_bind_generation_turn_request_and_answer_serial() {
        let mut board = Board::default();
        let desk = desk();
        let (_, actions) = board.view(&desk, true);
        let clicked = actions
            .into_iter()
            .find_map(|(_, a)| match a {
                Action::Answer(p, Some(0)) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(board.validate_permission(&desk, &clicked, Some(0)).is_ok());
        assert!(board.validate_permission(&desk, &clicked, Some(1)).is_err());
        let mut changed = clicked.clone();
        changed.generation += 1;
        assert!(board.validate_permission(&desk, &changed, Some(0)).is_err());
        changed = clicked.clone();
        changed.turn += 1;
        assert!(board.validate_permission(&desk, &changed, Some(0)).is_err());
        changed = clicked.clone();
        changed.request.options[0].1 = "常に許可".into();
        assert!(board.validate_permission(&desk, &changed, Some(0)).is_err());
        board
            .answered
            .insert(clicked.id.clone(), clicked.serial + 1);
        assert!(board.validate_permission(&desk, &clicked, Some(0)).is_err());
        let next = board
            .permission(&clicked.id, &desk.manager.agents[&clicked.id])
            .unwrap();
        assert!(board.validate_permission(&desk, &next, Some(0)).is_ok());
    }

    #[test]
    fn non_fx_agents_and_their_tasks_are_inspectable_but_not_executable() {
        let mut board = Board::default();
        let mut desk = desk();
        board
            .apply(&mut desk, Action::SelectTask("inspect".into()), false)
            .unwrap();
        assert!(
            board
                .view(&desk, false)
                .1
                .iter()
                .all(|(_, a)| !matches!(a, Action::Start(_) | Action::Run(_)))
        );
        for action in [
            Action::Start("agent-pi".into()),
            Action::Run("inspect".into()),
        ] {
            assert!(
                board
                    .apply(&mut desk, action, false)
                    .unwrap_err()
                    .contains("fx のみ")
            );
        }
        assert_eq!(desk.manager.agents["agent-pi"].state, State::Offline);
    }
}
