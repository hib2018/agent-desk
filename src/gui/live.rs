use super::*;
use crate::{
    backend::{ModelOptions, PermissionRequest},
    chat::{self, ChatConnection, ChatEvent},
    session::{Branch, SessionRow},
};
use std::{collections::HashMap, sync::mpsc, thread};

#[derive(Default)]
pub(super) struct Live {
    connection: Option<ChatConnection>,
    pub id: String,
    pub rows: Vec<SessionRow>,
    pub models: Option<ModelOptions>,
    pub busy: bool,
    pub status: String,
    pub permission: Option<(PermissionRequest, mpsc::Sender<Option<usize>>)>,
    pub serial: usize,
    drafts: HashMap<String, Entity<Input>>,
    pub focus: bool,
}
impl Live {
    pub fn connect(cx: &mut Context<Preview>) -> Self {
        let (send, ready) = mpsc::channel();
        let (shutdown, wait) = mpsc::channel();
        // chat::run は UI の終了通知まで接続と通信スレッドを所有する。
        let worker = thread::spawn(move || {
            if let Err(e) = chat::run(None, |connection| {
                send.send(Ok(connection))
                    .map_err(|_| std::io::Error::other("GUI 終了"))?;
                let _ = wait.recv();
                Ok(true)
            }) {
                let _ = send.send(Err(e.to_string()));
            }
        });
        let mut worker = Some(worker);
        cx.on_app_quit(move |this, cx| {
            let team = this.team.take();
            this.live.take();
            let _ = shutdown.send(());
            let worker = worker.take();
            cx.background_executor().spawn(async move {
                if let Some(team) = team {
                    team.shutdown();
                }
                if let Some(worker) = worker {
                    let _ = worker.join();
                }
            })
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
                if !matches!(
                    this.update(cx, |this, cx| {
                        this.poll_team(cx);
                        this.poll(&ready, cx)
                    }),
                    Ok(true)
                ) {
                    break;
                }
            }
        })
        .detach();
        Self {
            busy: true,
            status: "fx 接続中…".into(),
            ..Self::default()
        }
    }
    pub fn title(&self) -> String {
        self.rows
            .iter()
            .find(|r| r.entry.id == self.id)
            .map(|r| r.title())
            .filter(|s| !s.is_empty())
            .unwrap_or("新しい会話")
            .to_owned()
    }
    pub fn can_fork(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|c| c.capabilities.fork)
    }
    fn fail(&mut self, error: String) {
        self.status = error;
        self.busy = false;
    }
}
impl Preview {
    fn poll(
        &mut self,
        ready: &mpsc::Receiver<Result<ChatConnection, String>>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(live) = self.live.as_mut() else {
            return false;
        };
        if live.connection.is_none() {
            match ready.try_recv() {
                Ok(Ok(c)) => live.connection = Some(c),
                Err(mpsc::TryRecvError::Empty) => return true,
                error => {
                    live.fail(match error {
                        Ok(Err(e)) => e,
                        _ => "fx 接続失敗".into(),
                    });
                    cx.notify();
                    return false;
                }
            }
        }
        // 大きな応答でも描画とキー入力に制御を戻す。
        for _ in 0..128 {
            match self
                .live
                .as_ref()
                .unwrap()
                .connection
                .as_ref()
                .unwrap()
                .events
                .try_recv()
            {
                Ok(event) => {
                    self.event(event, cx);
                    cx.notify();
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    let live = self.live.as_mut().unwrap();
                    live.connection = None;
                    live.permission = None;
                    live.fail("fx 切断 · 再起動してください".into());
                    if let Some(team) = self.team.take() {
                        cx.background_executor()
                            .spawn(async move { team.shutdown() })
                            .detach();
                    }
                    self.sessions[0].transcript.chat.finish();
                    cx.notify();
                    return false;
                }
            }
        }
        true
    }
    pub(super) fn request(&mut self, request: ChatRequest) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if live.busy || self.sessions[0].transcript.chat.active {
            return;
        }
        if self.team.is_some()
            && matches!(
                request,
                ChatRequest::SwitchSession(..) | ChatRequest::Fork(..)
            )
        {
            live.status = "Agents で管理を終了してから切り替えてください".into();
            return;
        }
        let Some(c) = &live.connection else { return };
        if c.requests.send(request).is_ok() {
            live.busy = true;
            live.status = "fx 更新中…".into();
        } else {
            live.fail("fx 切断".into());
        }
    }
    pub(super) fn fork(&mut self) {
        let Some(live) = &self.live else { return };
        if !live.can_fork() {
            return;
        }
        if let Some(m) = self.sessions[0].transcript.chat.messages.last() {
            self.request(ChatRequest::Fork(
                Branch {
                    parent: live.id.clone(),
                    user: m.role == Role::User,
                    text: m.text.clone(),
                    range: 0..0,
                },
                None,
            ));
        }
    }
    pub(super) fn send_live(&mut self, cx: &mut Context<Self>) {
        let live = self.live.as_mut().unwrap();
        let session = &mut self.sessions[0];
        if live.busy || session.transcript.chat.active {
            return;
        }
        let Some(text) = session.input.read(cx).draft().map(str::to_owned) else {
            return;
        };
        if let Some(team) = &mut self.team {
            if team.busy || team.planning || team.view.locked {
                live.status = "Agents の状態を確認してください".into();
                cx.notify();
                return;
            }
            if team.mode != crate::tasks::team::Mode::Solo {
                team.begin(text);
                team.open = true;
                cx.notify();
                return;
            }
        }
        self.dispatch_live(text.clone(), text, cx);
    }
    pub(super) fn dispatch_live(
        &mut self,
        input: String,
        prompt: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let live = self.live.as_mut().unwrap();
        let session = &mut self.sessions[0];
        let Some(c) = &live.connection else {
            return false;
        };
        cx.notify();
        match c.send(&mut session.transcript.chat, prompt, &mut vec![], None) {
            Ok(i) => {
                session.transcript.chat.messages[i].text = input;
                session.input.update(cx, Input::take);
                session.transcript.changed(i);
                session.transcript.list.set_follow_mode(FollowMode::Tail);
                live.status = "fx 応答待ち".into();
                true
            }
            Err(e) => {
                live.fail(e.to_string());
                false
            }
        }
    }
    pub(super) fn stop(&mut self) {
        let chat = &mut self.sessions[self.selected].transcript.chat;
        let Some(live) = &mut self.live else {
            chat.finish();
            return;
        };
        if !chat.active {
            return;
        }
        live.status = "停止中…".into();
        if let Some((_, tx)) = live.permission.take() {
            let _ = chat.answer(tx, None);
        } else if let Err(e) = chat.cancel() {
            live.status = e.to_string();
        }
    }
    pub(super) fn answer(&mut self, choice: Option<usize>) {
        let Some(live) = &mut self.live else { return };
        if let Some((req, tx)) = live.permission.take() {
            let choice = choice.filter(|&i| i < req.options.len());
            live.status = match self.sessions[0].transcript.chat.answer(tx, choice) {
                Ok(()) => "fx 応答待ち".into(),
                Err(e) => e.to_string(),
            };
        }
    }
    fn event(&mut self, event: ChatEvent, cx: &mut Context<Self>) {
        let live = self.live.as_mut().unwrap();
        let session = &mut self.sessions[0];
        let t = &mut session.transcript;
        if let ChatEvent::Done(result, _) = &event
            && let Some(team) = &mut self.team
            && team.planning
        {
            let reply = t
                .chat
                .reply_index
                .filter(|_| matches!(result, Ok(false)) && !t.chat.cancelling)
                .map(|i| t.chat.messages[i].text.clone());
            team.finish(reply);
        }
        match event {
            ChatEvent::Switched(Ok((id, history, caps)), _) => {
                if !live.id.is_empty() && id != live.id {
                    let next = live
                        .drafts
                        .remove(&id)
                        .unwrap_or_else(|| Self::composer(cx));
                    live.drafts
                        .insert(live.id.clone(), std::mem::replace(&mut session.input, next));
                    live.focus = true;
                }
                live.id = id;
                live.connection.as_mut().unwrap().capabilities = caps;
                let mut chat = Conversation::default();
                live.models = chat.restore(history);
                *t = Transcript::new(chat);
                live.busy = false;
                self.request(ChatRequest::ListSessions);
            }
            event => live.apply(t, event),
        }
    }
}
impl Live {
    fn apply(&mut self, t: &mut Transcript, event: ChatEvent) {
        match event {
            ChatEvent::Switched(Ok(_), _) => unreachable!("セッション切替は入力欄と一緒に処理する"),
            ChatEvent::Sessions(Ok((mut rows, _))) => {
                rows.retain(|r| matches!(Provider::split(&r.entry.id), Ok((Provider::Fx, _))));
                self.rows = rows;
                self.busy = false;
                self.status = "Ready".into();
            }
            ChatEvent::ModelChanged(Ok(models)) => {
                self.models = Some(models);
                self.busy = false;
                self.status = "Ready".into();
            }
            ChatEvent::ModelChanged(Err(e))
            | ChatEvent::Sessions(Err(e))
            | ChatEvent::Switched(Err(e), _) => self.fail(e),
            ChatEvent::Started(cancel) => {
                if let Err(e) = t.chat.started(cancel) {
                    self.status = e.to_string();
                }
            }
            ChatEvent::Permission(req, tx) => {
                if t.chat.cancelling || !t.chat.active {
                    let _ = tx.send(None);
                } else {
                    self.serial += 1;
                    self.permission = Some((req, tx));
                    self.status = "権限確認待ち".into();
                }
            }
            ChatEvent::Done(result, _) => {
                self.permission = None;
                self.status = match result {
                    Err(e) => format!("送信エラー: {e}"),
                    Ok(cancelled) if cancelled || t.chat.cancelling => "停止しました".into(),
                    _ => "Ready".into(),
                };
                t.chat.finish();
            }
            ChatEvent::Notice(s) => {
                self.status = s.clone();
                t.chat.notice(s);
            }
            _ if !t.chat.active || t.chat.cancelling => {}
            ChatEvent::Text(s) => {
                let i = t.chat.text(&s);
                t.changed(i);
                self.status = "fx 出力中".into();
            }
            ChatEvent::Image(image) => {
                let i = t.chat.image(&image);
                t.changed(i);
            }
            ChatEvent::Tool(tool) => {
                self.status = tool.description();
                t.chat.tool(tool);
            }
            ChatEvent::ForkTab(_) => {}
        }
    }
}

#[test]
fn cancelled_turn_denies_late_permission_and_drops_text() {
    let mut live = Live::default();
    let mut t = Transcript::new(Conversation::default());
    t.start("質問".into());
    live.apply(&mut t, ChatEvent::Text("途中".into()));
    t.chat.cancel().unwrap();
    let (tx, rx) = mpsc::channel();
    live.apply(
        &mut t,
        ChatEvent::Permission(
            PermissionRequest {
                description: "操作".into(),
                options: vec![("yes".into(), "許可".into())],
            },
            tx,
        ),
    );
    assert_eq!(rx.try_recv().unwrap(), None);
    assert!(live.permission.is_none());
    live.apply(&mut t, ChatEvent::Text("遅延".into()));
    assert!(t.chat.active);
    live.apply(&mut t, ChatEvent::Done(Ok(true), None));
    live.apply(&mut t, ChatEvent::Text("遅延".into()));
    assert!(!t.chat.active);
    assert_eq!(t.chat.messages[1].text, "途中");
    assert_eq!(t.list.item_count(), 2);
}
#[test]
fn model_failure_keeps_current_and_releases_controls() {
    let mut live = Live {
        busy: true,
        models: Some(ModelOptions {
            current: "first".into(),
            choices: vec!["first".into(), "second".into()],
        }),
        ..Live::default()
    };
    let mut t = Transcript::new(Conversation::default());
    live.apply(&mut t, ChatEvent::ModelChanged(Err("拒否".into())));
    assert!(!live.busy);
    assert_eq!(live.status, "拒否");
    assert_eq!(live.models.unwrap().current, "first");
}
