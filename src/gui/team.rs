use super::{board, *};
use crate::{
    agents::Desk,
    tasks::{
        Proposal,
        team::{Mode, Plan, Planning, Run},
    },
};
use std::{sync::mpsc, thread};

#[derive(Clone, Default, PartialEq)]
pub(super) struct View {
    pub text: String,
    pub buttons: Vec<String>,
    pub notice: String,
    pub waiting: usize,
    pub locked: bool,
    pub draft: Option<String>,
    pub revision: u64,
}
enum Command {
    Click(u64, usize),
    Add(String, String, String),
    Begin(Mode, String),
    Finish(Option<String>),
}
enum Event {
    View(View, bool),
    Prompt(String, String),
    Failed(String),
}
pub(super) struct Team {
    tx: mpsc::Sender<Command>,
    rx: mpsc::Receiver<Event>,
    worker: thread::JoinHandle<()>,
    pub mode: Mode,
    pub view: View,
    pub busy: bool,
    pub open: bool,
    pub planning: bool,
}
impl Team {
    fn start(session: String) -> Self {
        let (tx, commands) = mpsc::channel();
        let (events, rx) = mpsc::channel();
        let worker = thread::spawn(move || match Desk::load_with_startup(false) {
            Ok(desk) => State {
                desk,
                session,
                ..State::default()
            }
            .run(commands, events),
            Err(e) => {
                let _ = events.send(Event::Failed(e));
            }
        });
        Self {
            tx,
            rx,
            worker,
            mode: Mode::Solo,
            view: View::default(),
            busy: true,
            open: true,
            planning: false,
        }
    }
    pub fn shutdown(self) {
        drop(self.tx);
        let _ = self.worker.join();
    }
    pub fn click(&mut self, i: usize) {
        if !self.busy && !self.planning {
            self.busy = self.tx.send(Command::Click(self.view.revision, i)).is_ok();
        }
    }
    pub fn add(&mut self, id: String, role: String, cwd: String) {
        if !self.busy && !self.planning && !self.view.locked {
            self.busy = self.tx.send(Command::Add(id, role, cwd)).is_ok();
        }
    }
    pub fn begin(&mut self, text: String) {
        if !self.busy && !self.planning {
            self.busy = self.tx.send(Command::Begin(self.mode, text)).is_ok();
        }
    }
    pub fn finish(&mut self, reply: Option<String>) {
        if self.planning {
            self.planning = false;
            self.open = true;
            self.busy = self.tx.send(Command::Finish(reply)).is_ok();
        }
    }
}
impl Preview {
    pub(super) fn enable_team(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = &mut self.team {
            t.open = !t.open;
            cx.notify();
            return;
        }
        let Some(l) = &self.live else { return };
        if l.busy || l.id.is_empty() || self.sessions[0].transcript.chat.active {
            return;
        }
        self.team = Some(Team::start(l.id.clone()));
        cx.notify();
    }
    pub(super) fn poll_team(&mut self, cx: &mut Context<Self>) {
        let Some(team) = &mut self.team else { return };
        let Some(live) = &mut self.live else { return };
        match team.rx.try_recv() {
            Ok(Event::View(view, ack)) => {
                if ack {
                    team.busy = false;
                }
                if view.waiting > team.view.waiting {
                    team.open = true;
                }
                team.view = view;
            }
            Ok(Event::Prompt(input, prompt)) => {
                let s = &mut self.sessions[0];
                team.busy = false;
                team.planning = true;
                // 準備中に編集された下書きや別のターンには計画を送信しない。
                let sent = if s.input.read(cx).draft() == Some(input.as_str())
                    && !s.transcript.chat.active
                    && !live.busy
                {
                    self.dispatch_live(input, prompt, cx)
                } else {
                    false
                };
                if !sent {
                    self.team.as_mut().unwrap().finish(None);
                }
            }
            Ok(Event::Failed(e)) => {
                live.status = format!("管理を開始できません: {e}");
                self.team = None;
            }
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => {
                live.status = "管理処理が終了しました".into();
                self.team = None;
            }
        }
        cx.notify();
    }
}

#[derive(Default)]
struct State {
    desk: Desk,
    session: String,
    board: board::Board,
    planning: Option<Planning>,
    plan: Option<Plan>,
    step: Option<Step>,
    notice: String,
    draft: Option<String>,
}
enum Step {
    Proposals(Vec<Proposal>),
    Confirm(Run),
    Armed(Run),
    Running(Run),
    Stopped(String),
}
enum Action {
    Register,
    Discard,
    Start,
    Launch,
    Review,
    Approve,
    Arm,
    Run,
    Pause,
    Cancel,
    Report,
    Board(board::Action),
}
impl State {
    fn run(mut self, commands: mpsc::Receiver<Command>, events: mpsc::Sender<Event>) {
        let mut revision = 0;
        let mut previous = View::default();
        let mut actions = vec![];
        let mut ack = true;
        loop {
            if let Err(e) = self.tick() {
                if self.step.is_some() {
                    self.step = Some(Step::Stopped(e.clone()));
                }
                self.notice = e;
            }
            let (mut view, next) = self.view();
            view.revision = revision;
            if ack || view != previous {
                revision += 1;
                view.revision = revision;
                actions = next;
                previous = view.clone();
                if events.send(Event::View(view, ack)).is_err() {
                    break;
                }
            }
            ack = false;
            let timeout = if self.desk.active() {
                Duration::from_millis(100)
            } else {
                Duration::from_secs(30)
            };
            let cmd = match commands.recv_timeout(timeout) {
                Ok(c) => c,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            };
            let result = match cmd {
                Command::Click(v, i)
                    if v == revision && i < actions.len() && self.planning.is_none() =>
                {
                    self.apply(actions.remove(i))
                }
                Command::Click(..) => Err("表示が更新されました。再確認してください".into()),
                Command::Add(id, role, cwd) => self.add(id, role, cwd),
                Command::Begin(mode, text) => {
                    if self.plan.is_some() || self.step.is_some() {
                        Err("先に計画を閉じてください".into())
                    } else {
                        match Planning::begin_for(
                            mode,
                            &self.session,
                            &text,
                            &self.desk,
                            Some(Provider::Fx),
                        ) {
                            Ok((planning, prompt)) => {
                                self.planning = Some(planning);
                                if events.send(Event::Prompt(text, prompt)).is_err() {
                                    break;
                                }
                                continue;
                            }
                            Err(e) => Err(e),
                        }
                    }
                }
                Command::Finish(reply) => self.finish(reply),
            };
            self.notice = result.unwrap_or_else(|e| e);
            ack = true;
        }
    }
    fn add(&mut self, id: String, role: String, cwd: String) -> Result<String, String> {
        if self.planning.is_some()
            || self.step.is_some()
            || self.plan.as_ref().is_some_and(|p| !p.registered())
        {
            return Err("計画を閉じてから登録してください".into());
        }
        if self.desk.manager.agents.contains_key(&id) {
            return Err("登録済みの ID です".into());
        }
        if role.chars().count() > 64
            || role.chars().any(char::is_control)
            || cwd.chars().any(char::is_control)
        {
            return Err("役割または作業場所が不正です".into());
        }
        let cfg = crate::agents::Config::parse(
            &serde_json::json!({"id":id,"role":role,"provider":"fx","cwd":cwd}),
        )?;
        self.desk.manager.put(cfg)?;
        if let Err(e) = self.desk.save() {
            self.desk.manager.agents.remove(&id);
            return Err(e);
        }
        Ok(format!("{id} · 登録済み（未起動）"))
    }
    fn finish(&mut self, reply: Option<String>) -> Result<String, String> {
        let planning = self.planning.take().ok_or("計画がありません")?;
        let Some(plan) = planning.finish(
            &self.session,
            &reply.ok_or("計画を中断しました")?,
            &self.desk,
        )?
        else {
            return Ok("分担なし".into());
        };
        if !plan.fx_only() {
            return Err("GUI の担当は fx のみです".into());
        }
        self.draft = plan.solo().then(|| plan.input.clone());
        self.plan = Some(plan);
        Ok("計画を確認してください".into())
    }
    fn tick(&mut self) -> Result<(), String> {
        self.desk.poll()?;
        if let (Some(Step::Running(run)), Some(plan)) = (&mut self.step, &self.plan)
            && run.tick(plan, &self.session, &mut self.desk)?
        {
            self.step = None;
            self.draft = Some(plan.report(&self.desk, &self.session)?);
            self.notice = "全件完了 · 報告案あり".into();
        }
        Ok(())
    }
    fn apply(&mut self, action: Action) -> Result<String, String> {
        use Action::*;
        if let Board(a) = action {
            return self.board.apply(&mut self.desk, a, self.step.is_some());
        }
        let p = self.plan.as_mut().ok_or("計画なし")?;
        let d = &mut self.desk;
        let s = &self.session;
        match action {
            Discard if self.step.is_none() => {
                self.plan = None;
                self.draft = None;
                return Ok("計画を閉じました".into());
            }
            Register if !p.registered() => {
                p.register(s, d)?;
                for spec in p.proposals(d)? {
                    let prop = spec.prepare()?;
                    d.tasks.link_proposal(&prop)?;
                    p.linked(&prop);
                    d.save()?;
                }
                return Ok("登録済み · 未送信".into());
            }
            Start => return p.start_owners(s, d),
            Launch => return p.launch(s, d),
            Report => self.draft = Some(p.report(d, s)?),
            Review => {
                let items = p
                    .batch(s, d)?
                    .into_iter()
                    .map(|spec| spec.prepare())
                    .collect::<Result<Vec<_>, _>>()?;
                self.step = Some(if items.is_empty() {
                    Step::Confirm(p.preview_run(s, d)?)
                } else {
                    Step::Proposals(items)
                });
            }
            Approve => {
                p.batch(s, d)?;
                let Some(Step::Proposals(items)) = self.step.take() else {
                    return Err("提案なし".into());
                };
                for item in items {
                    item.save_approved()?;
                }
                self.step = Some(Step::Confirm(p.preview_run(s, d)?));
            }
            Arm => {
                let Some(Step::Confirm(r)) = self.step.take() else {
                    return Err("要確認".into());
                };
                self.step = Some(Step::Armed(r));
            }
            Run => {
                let Some(Step::Armed(r)) = self.step.take() else {
                    return Err("未承認".into());
                };
                self.step = Some(Step::Running(r));
            }
            Pause => {
                if let Some(Step::Running(r)) = &mut self.step {
                    r.paused = !r.paused;
                }
            }
            Cancel => {
                if let Some(Step::Running(r)) = self.step.take() {
                    r.cancel(d)?;
                    return Ok("中止を要求しました".into());
                }
            }
            _ => return Err("操作できません".into()),
        }
        Ok(String::new())
    }
    fn view(&self) -> (View, Vec<Action>) {
        use Action::*;
        let locked = self.step.is_some();
        let (board, buttons) = self.board.view(&self.desk, locked);
        let mut controls = vec![];
        let mut text = String::new();
        if let Some(p) = &self.plan {
            text = p.display(&self.desk, true);
            match &self.step {
                Some(Step::Proposals(items)) => {
                    for item in items {
                        let detail = item.display();
                        text.push_str(&format!(
                            "\n\n提案確認 · 全項目\n{}",
                            detail
                                .split_once('\n')
                                .map_or(detail.as_str(), |(_, body)| body)
                        ));
                    }
                    controls.push(("提案を承認", Approve));
                }
                Some(Step::Confirm(r)) => {
                    text.push_str(&format!("\n\n実行範囲\n{}", r.display()));
                    controls.push(("実行範囲を承認", Arm));
                }
                Some(Step::Armed(_)) => controls.push(("実行開始", Run)),
                Some(Step::Running(r)) => {
                    controls.push((if r.paused { "再開" } else { "一時停止" }, Pause))
                }
                Some(Step::Stopped(e)) => text.push_str(&format!("\n停止: {e}")),
                None if p.registered() && p.has_tasks() => {
                    controls.push(("担当を起動", Start));
                    if p.mode == Mode::Auto {
                        controls.push(("自律実行を確認", Review));
                    } else {
                        controls.push(("非実装を実行", Launch));
                    }
                    controls.push(("報告案を作成", Report));
                }
                None if !p.registered() && !p.solo() => controls.push(("計画を登録", Register)),
                _ => {}
            }
            controls.push(if locked {
                ("中止", Cancel)
            } else {
                ("計画を閉じる", Discard)
            });
        }
        if let Some(draft) = &self.draft {
            text.push_str(&format!("\n\n下書き候補\n{draft}"));
        }
        let mut all = controls
            .into_iter()
            .map(|(label, a)| (label.to_owned(), a))
            .collect::<Vec<_>>();
        all.extend(buttons.into_iter().map(|(l, a)| (l, Board(a))));
        let (buttons, actions) = all.into_iter().unzip();
        (
            View {
                text: format!("{text}\n\n{board}"),
                notice: self.notice.clone(),
                waiting: self.desk.waiting(),
                buttons,
                draft: self.draft.clone(),
                locked,
                revision: 0,
            },
            actions,
        )
    }
}

#[test]
fn plan_never_registers_or_starts_an_agent_on_receipt() {
    for provider in ["fx", "Pi"] {
        let mut state = State {
            session: "parent".into(),
            ..State::default()
        };
        state.planning = Some(
            Planning::begin_for(
                Mode::Team,
                "parent",
                "登録",
                &state.desk,
                Some(Provider::Fx),
            )
            .unwrap()
            .0,
        );
        let response =
            serde_json::json!({"agents":[{"id":"coder","provider":provider,"role":"実装"}]});
        let outcome = state.finish(Some(response.to_string()));
        assert_eq!(outcome.is_ok(), provider == "fx");
        assert!(state.desk.manager.agents.is_empty());
        assert_eq!(
            state.view().0.buttons.iter().any(|b| b == "計画を登録"),
            provider == "fx"
        );
    }
}
