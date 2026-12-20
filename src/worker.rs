use crate::{
    agent_diff::Snapshot,
    backend::{self, BackendResult, PromptCancel, PromptEvent, PromptRejected, Provider},
};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Write},
    sync::{Arc, Mutex, mpsc},
};

#[derive(Default)]
struct Control {
    turn: Option<u64>,
    cancel: Option<PromptCancel>,
    cancelled: bool,
    answer: Option<mpsc::Sender<Option<usize>>>,
    stopped: bool,
}

fn emit(frame: Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{frame}")?;
    out.flush()
}

fn input(
    reader: impl BufRead,
    provider: Provider,
    control: &Mutex<Control>,
    jobs: &mpsc::Sender<Value>,
) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "ワーカーの入力が不正です");
    for line in reader.lines() {
        let frame: Value = serde_json::from_str(&line?).map_err(|_| invalid())?;
        let op = frame["op"].as_str().ok_or_else(invalid)?;
        if op == "stop" {
            break;
        }
        let turn = frame["turn"].as_u64().ok_or_else(invalid)?;
        let mut state = control.lock().unwrap();
        match op {
            "send" => {
                if state.turn.is_some() || !frame["text"].is_string() {
                    return Err(invalid());
                }
                state.turn = Some(turn);
                jobs.send(frame).map_err(|_| invalid())?;
            }
            "cancel" if state.turn == Some(turn) => {
                state.cancelled = true;
                // fx は権限確認で選択なしを返すと、アダプター自身がターンを中止する。
                let answer = state.answer.take();
                if provider == Provider::Fx && answer.is_some() {
                    continue;
                }
                let cancel = state.cancel.take();
                drop(state);
                if let Some(handle) = cancel {
                    handle.send()?;
                }
                drop(answer);
            }
            "answer" if state.turn == Some(turn) => {
                // 権限確認前や別ターンの回答を次の要求に持ち越さない。
                if let Some(reply) = state.answer.take() {
                    let choice = frame["choice"]
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok());
                    let _ = reply.send(choice);
                }
            }
            "answer" | "cancel" => (),
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

fn prompt(
    session: &mut dyn backend::AgentBackend,
    control: &Mutex<Control>,
    turn: u64,
    text: &str,
) -> BackendResult<bool> {
    let mut event = |event: PromptEvent<'_>| match event {
        PromptEvent::Started(cancel) => {
            let mut state = control.lock().unwrap();
            if state.cancelled {
                drop(state);
                cancel.send()
            } else {
                state.cancel = Some(cancel);
                Ok(())
            }
        }
        PromptEvent::Text(text) => emit(json!({"event":"text","turn":turn,"text":text})),
        PromptEvent::Image(_) => Ok(()),
        PromptEvent::Tool(tool) => {
            let title = tool.title.or(tool.kind).unwrap_or(tool.id);
            let text = [Some(title), tool.target, tool.status]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            emit(json!({"event":"tool","turn":turn,"text":text}))
        }
    };
    let mut permission = |request: &backend::PermissionRequest| {
        let mut state = control.lock().unwrap();
        if state.stopped || state.cancelled {
            return Ok(None);
        }
        let (answer, reply) = mpsc::channel();
        state.answer = Some(answer);
        let options = request
            .options
            .iter()
            .map(|(_, label)| label)
            .collect::<Vec<_>>();
        emit(
            json!({"event":"permission","turn":turn,"text":request.description,"options":options}),
        )?;
        drop(state);
        Ok(reply.recv().ok().flatten().filter(|&n| n < options.len()))
    };
    session.prompt(text, vec![], &mut event, &mut permission)
}

pub fn run(provider: Provider, target: Option<String>, model: Option<String>) -> BackendResult<()> {
    let result = serve(provider, target, model);
    if let Err(e) = &result {
        let _ = emit(json!({"event":"fatal","text":e.to_string()}));
    }
    result
}

fn serve(provider: Provider, target: Option<String>, model: Option<String>) -> BackendResult<()> {
    let (mut session, history) = if provider == Provider::Fx {
        backend::connect(None, Some(crate::workspace::note_instructions()), target)?
    } else {
        provider.connect_external(target)?
    };
    let control = Arc::new(Mutex::new(Control::default()));
    let (jobs, rx) = mpsc::channel();
    let state = control.clone();
    let abort = session.abort_handle();
    let reader = std::thread::spawn(move || {
        let result = input(io::stdin().lock(), provider, &state, &jobs);
        let mut state = state.lock().unwrap();
        state.stopped = true;
        state.answer.take();
        drop(state);
        let _ = abort();
        result
    });
    let result = (|| -> BackendResult<()> {
        let mut current = history.model.map(|m| m.current).unwrap_or_default();
        if let Some(model) = model
            && current != model
        {
            current = session.set_model(&model)?.current;
            if current != model {
                return Err("指定したモデルを適用できません".into());
            }
        }
        if control.lock().unwrap().stopped {
            return Ok(());
        }
        let branch = std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "-q", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        emit(json!({"event":"ready","session":session.id(),"model":current,"branch":branch}))?;
        for job in rx {
            let turn = job["turn"].as_u64().unwrap();
            let before = Snapshot::capture();
            let state = control.lock().unwrap();
            if state.stopped {
                break;
            }
            let cancelled = state.cancelled;
            drop(state);
            let result = if cancelled {
                Ok(true)
            } else if let Err(e) = crate::tasks::validate(&job, session.id()) {
                Err(PromptRejected::BeforeTurn(e.to_string()).into())
            } else {
                prompt(
                    session.as_mut(),
                    &control,
                    turn,
                    job["text"].as_str().unwrap(),
                )
            };
            {
                let mut state = control.lock().unwrap();
                state.cancel.take();
                if state.stopped {
                    break;
                }
            }
            let diff = before
                .and_then(Snapshot::finish)
                .unwrap_or_else(|e| format!("比較不能: {e}"));
            let mut done = json!({"event":"done","turn":turn,"cancelled":matches!(result,Ok(true)),"diff":diff});
            if let Err(e) = &result {
                done["error"] = json!(e.to_string());
            }
            {
                let mut state = control.lock().unwrap();
                if state.stopped {
                    break;
                }
                *state = Control::default();
            }
            emit(done)?;
            if let Err(e) = result
                && !e.is::<PromptRejected>()
            {
                return Err(e);
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = session.abort_handle()();
    }
    let _ = session.close();
    // 接続先が先に切断された場合は、親の stdin が開いたままでも終了する。
    if control.lock().unwrap().stopped {
        reader
            .join()
            .map_err(|_| "ワーカー入力の読み取りに失敗しました")??;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_answers_and_cancels_do_not_touch_active_turn() {
        let (jobs, _) = mpsc::channel();
        let (answer, reply) = mpsc::channel();
        let control = Mutex::new(Control {
            turn: Some(2),
            answer: Some(answer),
            ..Default::default()
        });
        let lines = br#"{"op":"answer","turn":1,"choice":0}
{"op":"cancel","turn":1}
{"op":"answer","turn":2,"choice":null}
{"op":"answer","turn":2,"choice":1}"#;
        input(&lines[..], Provider::Fx, &control, &jobs).unwrap();
        assert_eq!(reply.try_recv().unwrap(), None);
        assert!(!control.lock().unwrap().cancelled);
    }

    #[test]
    fn malformed_or_concurrent_send_never_queues_a_second_prompt() {
        let (jobs, rx) = mpsc::channel();
        let control = Mutex::new(Control::default());
        let send = br#"{"op":"send","turn":1,"text":"test"}"#;
        input(&send[..], Provider::Fx, &control, &jobs).unwrap();
        assert!(input(&send[..], Provider::Fx, &control, &jobs).is_err());
        assert!(input(&b"{"[..], Provider::Fx, &control, &jobs).is_err());
        assert_eq!(rx.try_iter().count(), 1);
    }
}
