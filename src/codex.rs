use crate::{
    Role,
    backend::{
        Abort, AgentBackend, BackendResult, Capabilities, Events, HistoryMessage, ModelOptions,
        PermissionRequest, Permissions, PromptCancel, PromptEvent, PromptRejected, Provider,
        SessionHistory, ToolUpdate, terminal_text,
    },
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

pub fn connect(target: Option<String>) -> BackendResult<(Box<dyn AgentBackend>, SessionHistory)> {
    let (session, history) = Codex::start(Command::new("codex"), target.as_deref())?;
    Ok((Box::new(session), history))
}

struct Codex {
    child: Arc<Mutex<Child>>,
    input: Arc<Mutex<ChildStdin>>,
    output: mpsc::Receiver<io::Result<Value>>,
    pending: VecDeque<Value>,
    thread: String,
    sequence: u64,
}

fn send(input: &Mutex<ChildStdin>, frame: Value) -> io::Result<()> {
    writeln!(input.lock().unwrap(), "{frame}")
}

impl Codex {
    fn start(mut command: Command, target: Option<&str>) -> BackendResult<(Self, SessionHistory)> {
        if let Some(id) = target {
            Provider::split(id)?;
            if id.contains(':') {
                return Err("Codex のスレッド ID が不正です".into());
            }
        }
        let cwd = std::env::current_dir()?;
        let mut child = command
            .args(["app-server", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Codex を起動できません: {e}"))?;
        let reader = BufReader::new(child.stdout.take().unwrap());
        let (tx, output) = mpsc::sync_channel(32);
        let mut session = Self {
            input: Arc::new(Mutex::new(child.stdin.take().unwrap())),
            child: Arc::new(Mutex::new(child)),
            output,
            pending: VecDeque::new(),
            thread: String::new(),
            sequence: 0,
        };
        std::thread::spawn(move || {
            for line in reader.lines() {
                let frame = line.and_then(|s| serde_json::from_str(&s).map_err(io::Error::other));
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        session.request(
            "initialize",
            json!({"clientInfo":{"name":"agent-desk","version":env!("CARGO_PKG_VERSION")}}),
        )?;
        send(&session.input, json!({"method":"initialized","params":{}}))?;
        let mut params =
            json!({"approvalPolicy":"on-request","approvalsReviewer":"user","sandbox":"read-only"});
        let result = if let Some(id) = target {
            // cwd を上書きせず、再開したスレッドの元の作業場所を確認する。
            params["threadId"] = json!(id);
            session.request("thread/resume", params)?
        } else {
            params["cwd"] = json!(cwd);
            session.request("thread/start", params)?
        };
        let thread = &result["thread"];
        let id = thread["id"]
            .as_str()
            .ok_or("Codex のスレッド ID がありません")?;
        Provider::split(id)?;
        if id.contains(':')
            || target.is_some_and(|s| s != id)
            || thread["cwd"] != json!(cwd)
            || result["cwd"] != json!(cwd)
        {
            return Err("Codex のスレッド ID または作業ディレクトリが一致しません".into());
        }
        if result["approvalPolicy"] != "on-request"
            || result["approvalsReviewer"] != "user"
            || result["sandbox"]["type"] != "readOnly"
        {
            return Err("Codex の承認・サンドボックス設定を確認できません".into());
        }
        session.thread = id.to_owned();
        let mut history = SessionHistory::default();
        history.model = result["model"].as_str().map(|id| ModelOptions {
            current: id.into(),
            choices: vec![],
        });
        if target.is_some() {
            for turn in thread["turns"]
                .as_array()
                .ok_or("Codex の会話履歴がありません")?
            {
                for item in turn["items"].as_array().ok_or("Codex の履歴が不正です")? {
                    if let Some(message) = history_message(item) {
                        history.messages.push(message);
                    }
                    if let Some(tool) = tool_update(item, true) {
                        history.tools.push_back(tool);
                    }
                }
            }
        }
        Ok((session, history))
    }

    fn read(&self) -> BackendResult<Value> {
        match self.output.recv_timeout(Duration::from_secs(15)) {
            Ok(frame) => Ok(frame?),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err("Codex の要求がタイムアウトしました".into())
            }
            Err(_) => Err("Codex が切断されました".into()),
        }
    }

    fn request(&mut self, method: &str, params: Value) -> BackendResult<Value> {
        self.sequence += 1;
        send(
            &self.input,
            json!({"id":self.sequence,"method":method,"params":params}),
        )?;
        loop {
            let mut frame = self.read()?;
            if frame.get("method").is_some() {
                if frame.get("id").is_some() {
                    self.reject(&frame["id"])?;
                } else if method == "turn/start" && frame["params"]["threadId"] == self.thread {
                    // 開始応答より先に届いた通知も、確定したターン ID で照合する。
                    self.pending.push_back(frame);
                }
            } else if frame["id"] == self.sequence {
                if frame.get("error").is_some() {
                    let message = {
                        let message = frame["error"]["message"].as_str().unwrap_or("要求エラー");
                        terminal_text(crate::backend::failure_hint(message).unwrap_or(message))
                    };
                    let err = format!("Codex {method}: {message}");
                    return if method == "turn/start" {
                        Err(PromptRejected::BeforeTurn(err).into())
                    } else {
                        Err(err.into())
                    };
                }
                if !frame["result"].is_object() {
                    return Err("Codex の応答が不正です".into());
                }
                return Ok(frame["result"].take());
            }
        }
    }

    fn reject(&self, id: &Value) -> io::Result<()> {
        send(
            &self.input,
            json!({"id":id,"error":{"code":-32601,"message":"Unsupported request"}}),
        )
    }
}

fn history_message(item: &Value) -> Option<HistoryMessage> {
    let (role, text) = match item["type"].as_str()? {
        "userMessage" => (
            Role::User,
            item["content"]
                .as_array()?
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect::<String>(),
        ),
        "agentMessage" => (Role::Agent, item["text"].as_str()?.to_owned()),
        _ => return None,
    };
    Some(HistoryMessage {
        role,
        text,
        markers: vec![],
        attachments: vec![],
        message_id: item["id"].as_str().map(str::to_owned),
    })
}

fn tool_update(item: &Value, starts_call: bool) -> Option<ToolUpdate> {
    let kind = item["type"].as_str()?;
    let target = match kind {
        "commandExecution" => item["command"].as_str(),
        "fileChange" => item["changes"][0]["path"].as_str(),
        "mcpToolCall" | "dynamicToolCall" => item["tool"].as_str(),
        "webSearch" => item["query"].as_str(),
        _ => return None,
    };
    Some(ToolUpdate {
        id: item["id"].as_str()?.to_owned(),
        starts_call,
        title: Some(kind.into()),
        target: target.map(terminal_text),
        kind: Some(kind.into()),
        status: item["status"]
            .as_str()
            .map(|s| if s == "inProgress" { "in_progress" } else { s })
            .map(str::to_owned),
    })
}

impl Codex {
    fn approval(
        &self,
        frame: &Value,
        items: &HashMap<String, Value>,
        choose: &mut Permissions<'_>,
    ) -> BackendResult<()> {
        let p = &frame["params"];
        let id = &frame["id"];
        let Some(key) = p["itemId"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(self.reject(id)?);
        };
        let item = items.get(key).unwrap_or(&Value::Null);
        let method = frame["method"].as_str().unwrap_or_default();
        let details = match method {
            "item/commandExecution/requestApproval"
                if p["command"]
                    .as_str()
                    .or_else(|| item["command"].as_str())
                    .is_some_and(|s| !s.is_empty())
                    || p["networkApprovalContext"].is_object() =>
            {
                item
            }
            "item/fileChange/requestApproval"
                if item["changes"].as_array().is_some_and(|a| !a.is_empty()) =>
            {
                item
            }
            "item/permissions/requestApproval" if p["permissions"].is_object() => &Value::Null,
            _ => return Ok(self.reject(id)?),
        };
        let permissions_request = method == "item/permissions/requestApproval";
        let allow = if permissions_request {
            "このターン中のみ許可"
        } else {
            "今回のみ許可"
        };
        let request = PermissionRequest {
            description: terminal_text(&format!("Codex {method}: {p} {details}")),
            options: vec![
                ("accept".into(), allow.into()),
                ("decline".into(), "拒否".into()),
            ],
        };
        let decision = choose(&request)?
            .and_then(|n| request.selected_id(n))
            .unwrap_or("cancel");
        let result = if permissions_request {
            let permissions = if decision == "accept" {
                p["permissions"].clone()
            } else {
                json!({})
            };
            json!({"permissions":permissions,"scope":"turn"})
        } else {
            json!({"decision":decision})
        };
        Ok(send(&self.input, json!({"id":id,"result":result}))?)
    }
}

impl AgentBackend for Codex {
    fn id(&self) -> &str {
        &self.thread
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: true,
            permissions: true,
            ..Default::default()
        }
    }
    fn prompt(
        &mut self,
        message: &str,
        images: Vec<Value>,
        event: &mut Events<'_>,
        choose: &mut Permissions<'_>,
    ) -> BackendResult<bool> {
        if !images.is_empty() {
            return Err(
                PromptRejected::BeforeTurn("Codex は画像添付に対応していません".into()).into(),
            );
        }
        self.pending.clear();
        let result = self.request(
            "turn/start",
            json!({"threadId":self.thread,"input":[{"type":"text","text":message}]}),
        )?;
        let turn = result["turn"]["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("Codex のターン ID がありません")?;
        self.sequence += 1;
        let interrupt = json!({"id":self.sequence,"method":"turn/interrupt","params":{"threadId":self.thread,"turnId":turn}});
        let input = Arc::downgrade(&self.input);
        event(PromptEvent::Started(PromptCancel(Box::new(move || {
            if let Some(input) = input.upgrade() {
                send(&input, interrupt)?;
            }
            Ok(())
        }))))?;
        let mut streamed = HashSet::new();
        let mut items = HashMap::new();
        loop {
            let frame = match self.pending.pop_front() {
                Some(frame) => frame,
                None => self.output.recv().map_err(|_| "Codex が切断されました")??,
            };
            let Some(method) = frame["method"].as_str() else {
                if frame["id"] == self.sequence && frame.get("error").is_some() {
                    return Err("Codex の中止に失敗しました".into());
                }
                continue;
            };
            let p = &frame["params"];
            let active = p["threadId"] == self.thread && p["turnId"] == turn;
            if let Some(id) = frame.get("id") {
                if active && (id.is_i64() || id.is_string()) {
                    self.approval(&frame, &items, choose)?;
                } else {
                    self.reject(id)?;
                }
                continue;
            }
            if method == "turn/completed" && p["threadId"] == self.thread && p["turn"]["id"] == turn
            {
                return match p["turn"]["status"].as_str() {
                    Some("completed") => Ok(false),
                    Some("interrupted") => Ok(true),
                    Some("failed") => Err(PromptRejected::AfterStart(
                        crate::backend::failure_hint(
                            p["turn"]["error"]["message"].as_str().unwrap_or_default(),
                        )
                        .unwrap_or("Codex の応答に失敗しました。モデルと認証設定を確認してください")
                        .into(),
                    )
                    .into()),
                    _ => Err("Codex の終了状態が不正です".into()),
                };
            }
            if !active {
                continue;
            }
            match method {
                "item/agentMessage/delta" => {
                    if let (Some(id), Some(text)) = (p["itemId"].as_str(), p["delta"].as_str()) {
                        streamed.insert(id.to_owned());
                        event(PromptEvent::Text(text))?;
                    }
                }
                "item/started" | "item/completed" => {
                    let item = &p["item"];
                    let Some(id) = item["id"].as_str() else {
                        continue;
                    };
                    let started = method == "item/started";
                    if let Some(tool) = tool_update(item, started) {
                        if started {
                            items.insert(id.to_owned(), item.clone());
                        } else {
                            items.remove(id);
                        }
                        event(PromptEvent::Tool(tool))?;
                    } else if !started
                        && item["type"] == "agentMessage"
                        && streamed.insert(id.to_owned())
                        && let Some(text) = item["text"].as_str()
                    {
                        event(PromptEvent::Text(text))?;
                    }
                }
                _ => {}
            }
        }
    }
    fn abort_handle(&self) -> Abort {
        let child = self.child.clone();
        Box::new(move || child.lock().unwrap().kill())
    }
    fn close(self: Box<Self>) -> BackendResult<()> {
        let mut child = self.child.lock().unwrap();
        if child.try_wait()?.is_none() {
            child.kill()?;
            child.wait()?;
        }
        Ok(())
    }
}
impl Drop for Codex {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(target: Option<&str>, script: &str) -> BackendResult<(Codex, SessionHistory)> {
        let mut command = Command::new("python3");
        let setup = r#"
import json, os, signal, sys
signal.alarm(8)
def read(): return json.loads(input())
def emit(**frame): print(json.dumps(frame), flush=True)
def start(turn):
    req = read()
    assert req['method'] == 'turn/start' and req['params']['threadId'] == 'thread'
    assert req['params']['input'] == [dict(type='text',text='hello')]
    emit(id=req['id'],result=dict(turn=dict(id=turn)))
def done(turn, status):
    emit(method='turn/completed',params=dict(threadId='thread',turn=dict(id=turn,status=status)))
assert sys.argv[1:] == ['app-server','--stdio']
req = read()
assert req['method'] == 'initialize'
emit(id=req['id'],result={})
assert read()['method'] == 'initialized'
req = read()
p = req['params']
assert p['approvalPolicy'] == 'on-request' and p['approvalsReviewer'] == 'user' and p['sandbox'] == 'read-only'
if os.environ['TARGET']:
    assert req['method'] == 'thread/resume' and p['threadId'] == os.environ['TARGET'] and 'cwd' not in p
else:
    assert req['method'] == 'thread/start' and p['cwd'] == os.getcwd()
thread = dict(id='thread',cwd=os.getcwd(),turns=[dict(items=[dict(type='agentMessage',id='old',text='history')])])
emit(id=req['id'],result=dict(thread=thread,cwd=os.getcwd(),approvalPolicy='on-request',approvalsReviewer='user',sandbox=dict(type='readOnly')))
params = dict(threadId='thread',turnId='one',itemId='item')
command = 'item/commandExecution/requestApproval'
"#;
        command
            .args(["-I", "-c", &format!("{setup}\n{script}")])
            .env("TARGET", target.unwrap_or_default());
        Codex::start(command, target)
    }

    #[test]
    fn interleaved_events_and_explicit_approvals() {
        let (mut session,_) = fake(None,r#"
emit(method='item/agentMessage/delta',params=dict(params,delta='first'))
start('one')
emit(method='item/agentMessage/delta',params=dict(params,threadId='other',delta='wrong'))
emit(method='item/completed',params=dict(params,item=dict(type='agentMessage',id='item',text='first')))
emit(method='item/started',params=dict(params,item=dict(type='commandExecution',id='item',command='pwd')))
for key,decision in [('a','accept'),(3,'decline'),(4,'cancel')]:
    emit(method=command,id=key,params=params)
    assert read() == dict(id=key,result=dict(decision=decision))
emit(method='unknown',id=5,params=params)
assert read()['error']['code'] == -32601
emit(method='item/permissions/requestApproval',id=6,params=dict(params,permissions=dict(network=dict(enabled=True))))
assert read()['result']['permissions'] == {}
done('one','completed')
"#).unwrap();
        let mut text = String::new();
        let mut tools = 0;
        let mut decisions = [Some(0), Some(1), None, None].into_iter();
        let interrupted = session
            .prompt(
                "hello",
                vec![],
                &mut |event| {
                    match event {
                        PromptEvent::Text(s) => text.push_str(s),
                        PromptEvent::Tool(_) => tools += 1,
                        _ => {}
                    }
                    Ok(())
                },
                &mut |_| Ok(decisions.next().unwrap()),
            )
            .unwrap();
        assert!(!interrupted);
        assert_eq!(text, "first");
        assert_eq!(tools, 1);
        assert_eq!(decisions.len(), 0);
    }

    #[test]
    fn resume_interrupt_and_continue_ignore_late_events() {
        assert!(fake(Some("wrong"), "").is_err());
        let (mut session,history)=fake(Some("thread"),r#"
start('one')
req=read()
assert req['method']=='turn/interrupt' and req['params']==dict(threadId='thread',turnId='one')
emit(id=req['id'],result={})
done('one','interrupted')
start('two')
emit(method='item/agentMessage/delta',params=dict(params,delta='late'))
emit(method=command,id='late',params=dict(params,command='pwd'))
assert 'error' in read()
done('one','interrupted')
emit(method='item/completed',params=dict(params,turnId='two',item=dict(type='agentMessage',id='new',text='next')))
done('two','completed')
"#).unwrap();
        assert_eq!(history.messages[0].text, "history");
        assert!(
            session
                .prompt(
                    "hello",
                    vec![],
                    &mut |e| {
                        if let PromptEvent::Started(handle) = e {
                            handle.send()?;
                        }
                        Ok(())
                    },
                    &mut |_| panic!()
                )
                .unwrap()
        );
        let mut text = String::new();
        assert!(
            !session
                .prompt(
                    "hello",
                    vec![],
                    &mut |e| {
                        if let PromptEvent::Text(s) = e {
                            text.push_str(s);
                        }
                        Ok(())
                    },
                    &mut |_| panic!()
                )
                .unwrap()
        );
        assert_eq!(text, "next");
    }

    #[test]
    fn failed_turn_explains_timeout_without_diagnostics() {
        let (mut session, _) = fake(None, r#"
start('one')
emit(method='turn/completed',params=dict(threadId='thread',turn=dict(id='one',status='failed',error=dict(message='timed out secret'))))
"#).unwrap();
        let err = session
            .prompt("hello", vec![], &mut |_| Ok(()), &mut |_| panic!())
            .unwrap_err();
        assert!(err.to_string().contains("タイムアウト"));
        assert!(!err.to_string().contains("secret"));
    }

    #[test]
    fn disconnect_during_approval_fails_prompt() {
        let (mut session, _) = fake(
            None,
            r#"
start('one')
emit(method=command,id='a',params=dict(params,command='pwd'))
"#,
        )
        .unwrap();
        let mut asked = false;
        assert!(
            session
                .prompt("hello", vec![], &mut |_| Ok(()), &mut |_| {
                    asked = true;
                    Ok(None)
                })
                .is_err()
        );
        assert!(asked);
    }
}
