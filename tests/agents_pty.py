import codecs
from contextlib import ExitStack, contextmanager
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unicodedata


MOCK_FX = r'''
import json
import os
from pathlib import Path
import sys
import time


def emit(**frame):
    print(json.dumps(dict(jsonrpc='2.0', **frame)), flush=True)


def update(text):
    emit(method='session/update', params=dict(sessionId=session, update=dict(
        sessionUpdate='agent_message_chunk', content=dict(type='text', text=text + '\n'))))


if sys.argv[1:] == ['usage', '--json']:
    print('{}')
    sys.exit()
assert sys.argv[1:] == ['acp', '--auto'], sys.argv
session = f'fake-{os.getpid()}'
cwd = Path.cwd()
if os.environ.get('MOCK_PANEL'):
    with (Path(os.environ['HOME']) / 'processes.jsonl').open('a') as log:
        log.write(json.dumps([os.getpid(), os.getppid()]) + '\n')
model = 'fixture-model'
config = dict(configOptions=[dict(id='model', type='select', currentValue=model,
                                  options=[dict(value=model)])])
for line in sys.stdin:
    req = json.loads(line)
    method = req['method']
    request_id = req['id']
    if method == 'initialize':
        result = {'protocolVersion': 1, 'agentCapabilities': {'loadSession': True, 'sessionCapabilities': {'list': {}}}}
    elif method in ('session/new', 'session/load'):
        assert Path(req['params']['cwd']) == cwd, req
        if method == 'session/load':
            session = req['params']['sessionId']
            assert session.startswith('fake-'), req
            if os.environ.get('REPLAY_PARENT'):
                log = Path(os.environ['HOME']) / 'prompts.jsonl'
                prompt = json.loads(log.read_text().splitlines()[0])[2]
                for chunk in (prompt[:15], prompt[15:]):
                    emit(method='session/update', params=dict(sessionId=session, update=dict(
                        sessionUpdate='user_message_chunk', messageId='parent', content=dict(type='text', text=chunk))))
                update('RestoredReply')
        result = dict(sessionId=session, **config)
    elif method == 'session/list':
        result = {'sessions': []}
    else:
        assert method == 'session/prompt' and req['params']['sessionId'] == session, req
        [prompt] = req['params']['prompt']
        text = prompt['text']
        with (Path(os.environ['HOME']) / 'prompts.jsonl').open('a') as log:
            log.write(json.dumps([session, str(cwd), text]) + '\n')
        stop = 'end_turn'
        if 'Task build ·' in text:
            (cwd / 'changed.rs').write_text('OnlyInBuildWorkspace\n')
        if 'AUTO_RESULT' in text and 'agent-desk-team' not in text:
            if 'ParallelChild' in text:
                gate = Path(os.environ['HOME']) / 'release'
                deadline = time.monotonic() + 10
                while not gate.exists():
                    assert time.monotonic() < deadline
                    time.sleep(0.02)
                update('{"ok":true,"summary":"ParallelResult"}')
            elif 'AuditChild' in text:
                if os.environ.get('MOCK_FAIL_AUDIT') == '1':
                    update('{"ok":false,"summary":"FailedCheck"}')
                else:
                    update('{"ok":true,"summary":"AuditResult"}')
            else:
                assert 'ImplementScope' in text, text
                if os.environ.get('MOCK_AUTO_CANCEL'):
                    cancel = json.loads(sys.stdin.readline())
                    assert cancel['method'] == '$/cancel_request'
                    stop = 'cancelled'
                update('{"ok":true,"summary":"BuildResult"}')
        elif text == 'permission':
            emit(id='permission-1', method='session/request_permission', params=dict(sessionId=session,
                toolCall=dict(toolCallId='sample', title=f'MockOperation {cwd.name}'),
                options=[dict(optionId='allow', name='Allow once', kind='allow_once'),
                         dict(optionId='reject', name='Reject once', kind='reject_once')]))
            answer = json.loads(sys.stdin.readline())
            assert answer == {'jsonrpc': '2.0', 'id': 'permission-1',
                'result': {'outcome': {'outcome': 'selected', 'optionId': 'allow'}}}, answer
            update('PermissionAccepted')
        elif 'RecruitFixture' in text:
            assert '候補: []' in text and '新規担当' in text
            proposal = dict(agents=[dict(id='alpha', provider='fx', role='CodeScan'),
                                    dict(id='beta', provider='Pi', role='ReviewCheck')])
            if 'OnlyRecruitFixture' not in text:
                proposal['tasks'] = [dict(id='scan', title='Check', agent='alpha', text='ScanChild', stage='調査'),
                                     dict(id='audit', title='Audit', agent='beta', text='AuditChild', stage='検証')]
            update(json.dumps(proposal, ensure_ascii=False))
        elif 'SoloChoice' in text and 'agent-desk-team' in text:
            update('{"solo":true}')
        elif ('QuickPlan' in text or 'AutoRunFixture' in text) and 'agent-desk-team' in text:
            update(json.dumps(dict(agents=[dict(id='coder', provider='fx', role='Dev'),
                                           dict(id='tester', provider='fx', role='QA')], tasks=[
                dict(id='build', title='Build', agent='coder', text='ImplementScope', stage='実装'),
                dict(id='audit', title='Check', agent='tester', text='AuditChild', stage='検証', depends=['build'])
            ]), ensure_ascii=False))
        elif 'ParallelFixture' in text and 'agent-desk-team' in text:
            update(json.dumps({'tasks':[dict(id=k, agent=k, stage='調査', text='ParallelChild', title=k) for k in ['left','right']]}, ensure_ascii=False))
        elif 'TeamFixture' in text and 'agent-desk-team' in text:
            update(json.dumps({'tasks': [
                dict(id='scan', title='Check', agent='left', text='ScanChild', stage='調査'),
                dict(id='audit', title='Audit', agent='right', text='AuditChild', stage='検証'),
            ]}, ensure_ascii=False))
        elif 'ReadonlyFixture' in text and 'agent-desk-team' in text:
            update(json.dumps({'tasks': [
                dict(id='safe', title='Check', agent='verify', text='ReadOnlyChild', stage='検証'),
                dict(id='write', title='Implement', agent='right', text='NoWriteChild', stage='実装'),
            ]}, ensure_ascii=False))
        elif 'AutoFixture' in text:
            update('AutoNaturalReply')
        elif 'ImplementScope' in text:
            update('BuildResult')
        elif 'ScanChild' in text:
            update('ScanResult')
        elif 'AuditChild' in text:
            update('AuditResult')
        elif text == 'gated':
            update('WaitingForGate')
            gate = cwd / f'{session}.release'
            deadline = time.monotonic() + 15
            while not gate.exists():
                assert time.monotonic() < deadline, gate
                time.sleep(0.02)
            gate.unlink()
            update('GateReleased')
        elif text == 'cancel':
            update('ReadyToCancel')
            cancel = json.loads(sys.stdin.readline())
            assert cancel == {'jsonrpc': '2.0', 'method': '$/cancel_request',
                              'params': {'id': request_id}}, cancel
            stop = 'cancelled'
        elif text == 'trace':
            emit(method='session/update', params=dict(sessionId=session, update=dict(
                sessionUpdate='tool_call', toolCallId='read1', kind='read', status='in_progress',
                title='Read the complete workspace instructions', rawInput=dict(path='nested/note.md', token='NeverDisplay'))))
            emit(method='session/update', params=dict(sessionId=session, update=dict(
                sessionUpdate='tool_call_update', toolCallId='read1', status='completed')))
            update('TraceReply')
        elif text == 'limited':
            emit(id=request_id, error=dict(code=-32000, message='HTTP 429 NeverDisplay'))
            continue
        elif text == 'truncated' or '(Task cutoff)' in text:
            update('PartialText')
            stop = 'max_tokens'
        elif text == 'fail':
            emit(id=request_id, error=dict(code=-32000, message='MockPromptRejected'))
            continue
        elif text == 'disconnect':
            update('MockBeforeDisconnect')
            sys.exit()
        else:
            prefix = 'MockReply ' if os.environ.get('MOCK_PANEL') else ''
            update(f'{prefix}{session} {cwd}: {text}')
        result = {'stopReason': stop}
    emit(id=request_id, result=result)
'''


class Worker:
    def __init__(self, process, stderr):
        self.process = process
        self.stderr = stderr
        self.pending = b''

    def send(self, op, **payload):
        self.process.stdin.write((json.dumps(dict(op=op, **payload)) + '\n').encode())
        self.process.stdin.flush()

    def expect(self, event, **fields):
        deadline = time.monotonic() + 8
        while b'\n' not in self.pending:
            remaining = deadline - time.monotonic()
            assert remaining > 0 and select.select([self.process.stdout], [], [], remaining)[0], (
                event, fields, self.pending, self.stderr.read_text())
            chunk = os.read(self.process.stdout.fileno(), 65536)
            assert chunk, (event, self.process.poll(), self.stderr.read_text())
            self.pending += chunk
        line, self.pending = self.pending.split(b'\n', 1)
        frame = json.loads(line)
        assert frame['event'] == event, frame
        assert all(frame.get(key) == value for key, value in fields.items()), frame
        return frame

    def done(self, turn, cancelled=False, error=None):
        frame = self.expect('done', turn=turn, cancelled=cancelled)
        assert isinstance(frame.get('diff'), str), frame
        if error is None:
            assert not frame.get('error'), frame
        else:
            assert error in frame.get('error', ''), frame

    def stop(self):
        self.send('stop')
        assert self.process.wait(timeout=8) == 0, self.stderr.read_text()
        assert not self.pending and not self.process.stdout.read(), self.pending


@contextmanager
def worker(executable, cwd, env, stderr):
    with stderr.open('wb') as log, subprocess.Popen(
        [executable, '--agent-worker', 'fx', '', ''], cwd=cwd, env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, start_new_session=True,
    ) as process:
        try:
            yield Worker(process, stderr)
        finally:
            if process.poll() is None:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait(timeout=8)


def fixture(root):
    mock = root / 'fx'
    mock.write_text(f'#!{sys.executable}\n' + MOCK_FX)
    mock.chmod(0o700)
    # PATH と状態保存先を隔離し、本物の fx や利用者データに触れない。
    return {**os.environ, 'PATH': str(root), 'HOME': str(root), 'XDG_STATE_HOME': str(root / 'state'),
            'TERM': 'xterm-256color', 'TERM_PROGRAM': 'test', 'REX_BLOCK': ''}


def test_workers(executable):
    with tempfile.TemporaryDirectory(prefix='agent-desk-agents-') as directory, ExitStack() as stack:
        root = Path(directory).resolve()
        env = fixture(root)
        first, second = root / 'first', root / 'second'
        first.mkdir()
        second.mkdir()
        a, b, c = [stack.enter_context(worker(executable, cwd, env, root / f'worker-{i}.stderr'))
                   for i, cwd in enumerate((first, first, second))]
        sessions = [w.expect('ready', model='fixture-model')['session'] for w in (a, b, c)]
        assert all(isinstance(s, str) and s.startswith('fake-') for s in sessions), sessions
        assert len(set(sessions)) == 3, sessions

        a.send('send', text='permission', turn=1)
        request = a.expect('permission', turn=1)
        assert 'MockOperation' in request['text'], request
        assert request['options'] == ['今回だけ許可: Allow once', '今回だけ拒否: Reject once'], request

        b.send('send', text='gated', turn=1)
        b.expect('text', turn=1, text='WaitingForGate\n')
        c.send('send', text='ping', turn=1)
        c.expect('text', turn=1, text=f'{sessions[2]} {second}: ping\n')
        c.done(1)

        a.send('answer', choice=1, turn=99)
        a.send('answer', choice=0, turn=1)
        a.expect('text', turn=1, text='PermissionAccepted\n')
        a.done(1)
        (first / f'{sessions[1]}.release').touch()
        b.expect('text', turn=1, text='GateReleased\n')
        b.done(1)

        a.send('send', text='cancel', turn=2)
        a.expect('text', turn=2, text='ReadyToCancel\n')
        a.send('cancel', turn=2)
        a.done(2, cancelled=True)
        a.send('send', text='fail', turn=3)
        a.done(3, error='MockPromptRejected')
        a.send('send', text='ping', turn=4)
        a.expect('text', turn=4, text=f'{sessions[0]} {first}: ping\n')
        a.done(4)

        c.send('send', text='gated', turn=2)
        c.expect('text', turn=2, text='WaitingForGate\n')
        for w in (a, b, c):
            w.stop()


@contextmanager
def tui(executable, cwd, env, *args):
    master, slave = pty.openpty()
    process = None
    decoder = codecs.getincrementaldecoder('utf-8')()
    tokens = re.compile(r'\x1b\][^\x1b\x07]*(?:\x1b\\|\x07)|\x1b\[[0-?]*[ -/]*[@-~]|\x1b(?![\[\]]).|[^\x1b]')
    pending, row, col, cells = '', 1, 1, {}
    cursor_visible = False

    def wait_for(*texts, absent='', cursor=None):
        nonlocal pending, row, col, cursor_visible
        deadline = time.monotonic() + 8
        # shortcut: ratatui の差分描画だけを復元し、別の端末制御が必要になったら見直す。
        while True:
            screen = '\n'.join(''.join(cells.get((y, x), ' ') for x in range(1, 146)) for y in range(1, 35))
            flat = ''.join(screen.split())
            if (all(''.join(text.split()) in flat for text in texts)
                    and (not absent or ''.join(absent.split()) not in flat)
                    and (cursor is None or cursor == cursor_visible)):
                return
            remaining = deadline - time.monotonic()
            assert remaining > 0 and select.select([master], [], [], remaining)[0], (texts, absent, screen)
            chunk = os.read(master, 65536)
            assert chunk, (texts, screen)
            pending += decoder.decode(chunk)
            end = 0
            while (token := tokens.match(pending, end)) is not None:
                end = token.end()
                value = token[0]
                if position := re.fullmatch(r'\x1b\[(\d*);?(\d*)H', value):
                    row, col = (int(part or '1') for part in position.groups())
                elif value == '\x1b[2J':
                    cells.clear()
                elif value in ('\x1b[?25l', '\x1b[?25h'):
                    cursor_visible = value.endswith('h')
                elif len(value) == 1 and value.isprintable():
                    if cells.get((row, col + 1)) == '':
                        cells.pop((row, col + 1))
                    cells[row, col] = value
                    col += 1
                    if unicodedata.east_asian_width(value) in ('W', 'F'):
                        cells[row, col] = ''
                        col += 1
            pending = pending[end:]

    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 34, 145, 0, 0))
        process = subprocess.Popen([executable, '--tui', *args], cwd=cwd, env=env,
                                   stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
        def quit_app():
            os.write(master, b'\x03\x03')
            deadline = time.monotonic() + 8
            while process.poll() is None and time.monotonic() < deadline:
                if select.select([master], [], [], 0.1)[0]:
                    os.read(master, 65536)
            assert process.wait(timeout=1) == 0

        yield lambda keys: os.write(master, keys), wait_for, quit_app
    finally:
        if process is not None and process.poll() is None:
            process.kill()
            process.wait(timeout=8)
        os.close(slave)
        os.close(master)


def test_panel(executable):
    with tempfile.TemporaryDirectory(prefix='agent-desk-panel-') as directory:
        root = Path(directory).resolve()
        env = {**fixture(root), 'MOCK_PANEL': '1'}
        first, second = root / 'first', root / 'second'
        first.mkdir()
        second.mkdir()

        (root / 'git').symlink_to('/usr/bin/git')
        for folder in (first, second):
            subprocess.run(['/usr/bin/git', 'init', '-q'], cwd=folder, env=env, check=True)

        def prompts():
            return [json.loads(line) for line in (root / 'prompts.jsonl').read_text().splitlines()]

        def open_panel():
            wait_for('Ready', cursor=True)
            send(b'\x1b')
            wait_for(cursor=False)
            send(b'A')
            wait_for('AGENTS', 'o 起動')

        def add(name, cwd):
            send(b'+')
            wait_for('追加 JSON')
            config = json.dumps(dict(id=name, provider='fx', cwd=str(cwd)))
            send(b'\x1b[200~' + config.encode() + b'\x1b[201~')
            send(b'\r')
            wait_for(f'{name} · Offline', f'{name} · fx', absent='追加 JSON')
            send(b'o')
            wait_for(f'{name} · Idle', f'{name} · fx fixture-model')

        def prompt(text):
            send(b'i')
            wait_for('送信 Enter · Esc 取消')
            send(text.encode() + b'\r')

        def approve(path):
            send(b'p')
            wait_for(f'MockOperation {path.name}', '1: 今回だけ許可: Allow once', '権限: 番号')
            send(b'1\r')
            wait_for('PermissionAccepted', absent='権限: 番号')

        def choose(keys, name):
            send(keys)
            wait_for(f'{name} · fx fixture-model')

        def assert_reaped():
            pids = {pid for line in (root / 'processes.jsonl').read_text().splitlines() for pid in json.loads(line)}
            assert pids
            for pid in pids:
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    continue
                raise AssertionError(f'mock provider or parent still running: {pid}')

        with tui(executable, root, env) as (send, wait_for, quit_app):
            open_panel()
            add('left', first)
            add('middle', first)
            add('right', second)
            choose(b'kk', 'left')
            prompt('gated')
            wait_for('left · Running', 'WaitingForGate')
            [(left_session, _, _)] = prompts()
            choose(b'j', 'middle')
            prompt('MustNotRun')
            wait_for('同一作業場所で実行中', 'left · Running', 'middle · Idle')
            assert [text for _, _, text in prompts()] == ['gated']
            send(b'\x1b')
            wait_for('o 起動', absent='送信 Enter · Esc 取消')
            choose(b'j', 'right')
            prompt('RightWhileGated')
            wait_for('left · Running', 'right · Idle', '▋ MockReply', 'RightWhileGated', '完了',
                     absent='送信 Enter')
            assert prompts()[-1][1:] == [str(second), 'RightWhileGated']
            (first / f'{left_session}.release').touch()
            choose(b'kk', 'left')
            wait_for('left · Idle', 'GateReleased')

            prompt('trace')
            wait_for('TraceReply', 'left · Idle')
            prompt('limited')
            wait_for('レート制限', absent='NeverDisplay')
            prompt('truncated')
            wait_for('出力トークン上限', 'PartialText')
            send(b'a')
            wait_for('left · ログ', 'Read the complete workspace', 'nested/note.md', 'レート制限', '出力トークン上限', absent='NeverDisplay')
            send(b'\x1b')
            wait_for('o 起動')
            choose(b'j', 'middle')
            send(b'a')
            wait_for('middle · ログ', 'ツール通知なし', absent='nested/note.md')
            send(b'\x1b')
            wait_for('o 起動')
            choose(b'k', 'left')
            prompt('permission')
            wait_for('left · WaitingForPermission')
            choose(b'jj', 'right')
            prompt('permission')
            wait_for('権限 2', 'left · WaitingForPermission', 'right · WaitingForPermission')
            approve(second)
            wait_for('権限 1', 'left · WaitingForPermission', 'right · Idle')
            choose(b'kk', 'left')
            approve(first)
            wait_for('権限 0', 'left · Idle', 'right · Idle')

            prompt('cancel')
            wait_for('left · Running', 'ReadyToCancel')
            send(b'x')
            wait_for('left · Idle', '中止')
            prompt('disconnect')
            wait_for('left · Failed', 'MockBeforeDisconnect', 'right · Idle')
            choose(b'jj', 'right')
            prompt('RightAfterFailure')
            wait_for('right · Idle', '▋ MockReply', 'RightAfterFailure', '完了', absent='送信 Enter')
            assert prompts()[-1][1:] == [str(second), 'RightAfterFailure']
            task = dict(id='job', title='fixture', text='TaskPrompt', agent='right', stage='調査', cwd=str(second))
            count = len(prompts())
            send(b't\x1b[200~' + json.dumps(task).encode() + b'\x1b[201~\r')
            wait_for('タスク保存')
            send(b'T')
            wait_for('job · Ready')
            assert len(prompts()) == count
            send(b'\x1b')
            wait_for('o 起動')
            send(b':edit job\r')
            wait_for('タスク JSON', 'TaskPrompt')
            send(b'\x1b')
            wait_for('o 起動', absent='タスク JSON')
            assert len(prompts()) == count
            cutoff = dict(task, id='cutoff')
            send(b't\x1b[200~' + json.dumps(cutoff).encode() + b'\x1b[201~\r')
            wait_for('タスク保存')
            send(b':run cutoff\r')
            wait_for('right · Idle', '出力トークン上限')
            send(b':show cutoff\r')
            wait_for('cutoff · Failed', 'PartialText', absent='o 起動')
            send(b'\x1b')
            wait_for('o 起動')
            send(b':retry cutoff\r')
            wait_for('cutoff Ready')
            assert len(prompts()) == count + 1
            send(b':run job\r')
            wait_for('right · WaitingForReview')
            assert 'TaskPrompt' in prompts()[-1][-1]
            send(b':done job\r')
            wait_for('job Done', 'right · Idle')
            child = dict(task, id='sub', parent='job', agent='middle', cwd=str(first), text='SubPrompt')
            send(b't\x1b[200~' + json.dumps(child).encode() + b'\x1b[201~\r')
            wait_for('タスク保存')
            send(b':run sub\r')
            wait_for('middle · WaitingForReview')
            assert prompts()[-1][1] == str(first) and 'TaskPrompt' not in prompts()[-1][-1]
            send(b':done sub\r')
            wait_for('sub Done')
            count = len(prompts())
            send(b':report job\r')
            wait_for('送信 Enter', 'SubPrompt', 'right · fx')
            assert len(prompts()) == count
            send(b'\r')
            wait_for('right · Idle', '完了', absent='送信 Enter')
            assert len(prompts()) == count+1 and 'SubPrompt' in prompts()[-1][-1]

            folder = second / 'prop-review-tmp' / 'review.9'
            folder.mkdir(parents=True)
            proposal = folder / 'proposal.txt'
            result = folder / 'proposal.review.txt'
            proposal.write_text('ApprovedScope\nApproval/Comment:\n\n')
            build = dict(task, id='build', stage='実装', review='review.9', depends=['job'])
            send(b't\x1b[200~' + json.dumps(build).encode() + b'\x1b[201~\r')
            wait_for('タスク保存')
            count = len(prompts())
            send(b':run build\r')
            wait_for('実装には approve ID')
            send(b'\x1b')
            wait_for('o 起動')
            result.write_text('ApprovedScope\nApproval/Comment:Approved\n\n')
            send(b':approve build\r')
            wait_for('実装確認', 'ApprovedScope')
            send(b'y')
            wait_for('承認済み・未送信')
            proposal.write_text('ChangedScope\nApproval/Comment:\n\n')
            result.write_text('ChangedScope\nApproval/Comment:Approved\n\n')
            send(b':run build\r')
            wait_for('再承認')
            assert len(prompts()) == count
            send(b'\x1b')
            wait_for('o 起動')
            send(b':approve build\r')
            wait_for('実装確認', 'ChangedScope')
            send(b'y')
            wait_for('承認済み・未送信')
            send(b':run build\r')
            wait_for('right · WaitingForReview')
            assert len(prompts()) == count+1 and 'ChangedScope' in prompts()[-1][-1]
            send(b'd')
            wait_for('OnlyInBuildWorkspace', absent='o 起動')
            assert not (first / 'changed.rs').exists()
            send(b'\x1b')
            wait_for('o 起動', absent='OnlyInBuildWorkspace')
            send(b':done build verified\r')
            wait_for('build Done')
            send(b's')
            wait_for('right · Offline')
            send(b'R')
            wait_for('right · Idle')
            prompt('gated')
            wait_for('right · Running', 'WaitingForGate')
            send(b'\x1b')
            wait_for('Ready', absent='AGENTS')
            quit_app()
        assert_reaped()

        before = prompts()
        with tui(executable, root, env) as (send, wait_for, quit_app):
            open_panel()
            wait_for('left · Offline', 'middle · Offline', 'right · Offline')
            send(b'jj')
            wait_for('right · fx', 'ChangedScope')
            send(b'\x1b[5~' * 10)
            wait_for('RightAfterFailure')
            send(b'T')
            wait_for('TASKS', 'cutoff · Ready', 'build · Done', absent='PartialText')
            send(b'\r')
            wait_for('cutoff · Ready', 'PartialText')
            send(b'\x1b')
            wait_for('TASKS', absent='PartialText')
            send(b'v')
            wait_for('cutoff · Ready', 'PartialText')
            send(b'\x1b[6~' * 3)
            wait_for('build · Done')
            assert prompts() == before
            send(b'\x1b')
            wait_for('TASKS')
            send(b'\x1b')
            wait_for('o 起動', absent='build · Done')
            checker = root / 'sakana'
            checker.write_text(f'#!{sys.executable}\n' + """
import sys, json, pathlib
assert '--deny-network' in sys.argv and 'read-only' in sys.argv
pathlib.Path('checked.log').write_text(sys.stdin.read())
print(json.dumps({'type':'item.completed','item':{'type':'agent_message','text':'CheckResult'}}))
print(json.dumps({'type':'turn.completed'}))
""")
            checker.chmod(0o700)
            config = dict(id='verify', provider='Sakana', cwd=str(second), role='検証')
            send(b'+\x1b[200~' + json.dumps(config).encode() + b'\x1b[201~\r')
            wait_for('verify · Offline')
            send(b'o')
            wait_for('verify · Idle')
            verification = dict(id='inspect', title='check', stage='検証', text='read diff',
                                cwd=str(second), depends=['build'], requires='read-only')
            send(b't\x1b[200~' + json.dumps(verification).encode() + b'\x1b[201~\r')
            wait_for('タスク保存')
            send(b':suggest inspect\r')
            wait_for('候補: verify')
            send(b':auto inspect verify\r')
            wait_for('Auto: inspect', '未送信')
            assert not (second / 'checked.log').exists()
            send(b':queue inspect\r')
            wait_for('verify · WaitingForReview', 'CheckResult')
            assert 'read diff' in (second / 'checked.log').read_text()
            quit_app()
        assert_reaped()
        before = prompts()
        with tui(executable, root, env) as (send, wait_for, quit_app):
            open_panel()
            send(b':focus inspect\r')
            wait_for('verify · Sakana')
            send(b'o')
            wait_for('verify · WaitingForReview')
            send(b':show build\r')
            wait_for('build · Done', 'ChangedScope', absent='o 起動')
            send(b'\x1b[6~' * 3)
            wait_for('OnlyInBuildWorkspace', 'verified')
            send(b'\x1b')
            wait_for('o 起動')
            assert prompts() == before
            send(b':done inspect OK\r')
            wait_for('inspect Done', 'verify · Idle')
            send(b':focus job\r')
            wait_for('right · fx')
            send(b'o')
            wait_for('right · Idle')
            send(b'mm')
            wait_for('AGENTS · Auto')
            for action in [b'n', b'y']:
                send(b'\x1b')
                wait_for('Ready', absent='AGENTS')
                send(b'iReadonlyFixture\r')
                wait_for('計画あり')
                send(b'\x1b')
                wait_for(cursor=False)
                send(b'AP')
                wait_for('チーム計画', 'ReadOnlyChild', 'NoWriteChild')
                send(action)
                if action == b'n':
                    wait_for('計画を破棄しました', absent='チーム計画')
                else:
                    wait_for('登録済み', 'queue safe')
                assert 'ReadOnlyChild' not in (second / 'checked.log').read_text()
            send(b'g')
            wait_for('safe · Review', 'write · Ready')
            assert 'ReadOnlyChild' in (second / 'checked.log').read_text()
            assert all('NoWriteChild' not in prompt for _, _, prompt in prompts())
            send(b'\x1b')
            wait_for('o 起動')
            send(b'm')
            wait_for('AGENTS · Solo')
            send(b'\x1b')
            wait_for('Ready', absent='AGENTS')
            send(b'itrace\r')
            wait_for('TraceReply', 'Ready')
            send(b'\x1b')
            wait_for(cursor=False)
            send(b'a')
            wait_for('アクティビティ', 'Read the complete workspace', 'nested/note.md', absent='NeverDisplay')
            quit_app()
        assert_reaped()


@contextmanager
def plan_tui(executable, root, **options):
    env = dict(fixture(root), MOCK_PANEL='1', **options)
    (root / 'git').symlink_to('/usr/bin/git')
    subprocess.run(['git', 'init', '-q'], cwd=root, env=env, check=True)
    (root / '.git/info/exclude').write_text('/prop-review-tmp/\n')
    with tui(executable, root, env) as (send, wait_for, quit_app):
        def agents():
            send(b'\x1b')
            wait_for(cursor=False)
            send(b'A')
            wait_for('AGENTS')

        def request(text):
            send(b'\x1b')
            wait_for(absent='AGENTS')
            send(b'i' + text + b'\r')
            wait_for('計画あり')
            send(b'\x1b')
            wait_for(cursor=False)
            send(b'P')
            wait_for('チーム計画')

        wait_for('Ready', cursor=True)
        agents()
        send(b'mm')
        wait_for('AGENTS · Auto')
        yield send, wait_for, quit_app, agents, request


def test_quick_plan(executable):
    with tempfile.TemporaryDirectory(prefix='agent-desk-quick-plan-') as directory:
        root = Path(directory).resolve()
        log = root / 'prompts.jsonl'
        with plan_tui(executable, root) as (send, wait_for, quit_app, agents, request):
            request(b'SoloChoice')
            wait_for('単独対応の提案')
            send(b'y')
            wait_for('❯ SoloChoice', cursor=True, absent='AGENTS')
            assert len(log.read_text().splitlines()) == 1
            send(b'\x7f' * len('SoloChoice'))
            wait_for('メッセージを入力')
            agents()
            wait_for('AGENTS · Solo')
            send(b'm')
            wait_for('AGENTS · Team')
            request(b'QuickPlan')
            wait_for('未承認の提案')
            assert not (root / 'prop-review-tmp').exists()
            send(b'e')
            wait_for('❯ QuickPlan', cursor=True, absent='AGENTS')
            send(b'\r')
            wait_for('計画あり')
            agents()
            send(b'P')
            wait_for('未承認の提案')
            send(b'y')
            wait_for('提案作成済み', 'review.task-')
            [proposal] = (root / 'prop-review-tmp').glob('review.*/proposal.txt')
            result = proposal.with_name('proposal.review.txt')
            assert not result.exists() and len(log.read_text().splitlines()) == 3
            send(b'o')
            wait_for('coder (fx · Idle)', 'tester (fx · Idle)')
            send(b'T\r')
            wait_for('build · Ready', 'ImplementScope')
            send(b'g')
            wait_for('a で提案と実装内容')
            send(b'a')
            wait_for('提案確認 · y')
            send(b'\x1b')
            wait_for('build · Ready', absent='提案確認 · y')
            assert not result.exists()
            send(b'a')
            wait_for('提案確認 · y')
            send(b'y')
            wait_for('実装確認 · y 承認のみ')
            send(b'y')
            wait_for('承認済み・未送信')
            assert len(log.read_text().splitlines()) == 3
            send(b'g')
            wait_for('build · Review', '差分')
            assert (root / 'changed.rs').read_text() == 'OnlyInBuildWorkspace\n'
            send(b'd')
            wait_for('build · Done')
            send(b'\x1b')
            wait_for('TASKS','audit · Ready')
            send(b'k\r')
            wait_for('audit · Ready','AuditChild')
            send(b'g')
            wait_for('audit · Review','AuditResult')
            send(b'd')
            wait_for('報告案あり', 'audit · Done')
            send(b'\x1b')
            wait_for('TASKS')
            send(b'\x1b')
            wait_for('o 起動',absent='TASKS')
            send(b'b')
            wait_for('❯ 親 audit への報告。', 'BuildResult', 'AuditResult', cursor=True, absent='AGENTS')
            assert len(log.read_text().splitlines()) == 5
            quit_app()


def test_auto_parallel(executable):
    with tempfile.TemporaryDirectory(prefix='agent-desk-parallel-') as directory:
        root = Path(directory).resolve()
        with plan_tui(executable, root) as (send, wait_for, quit_app, _, request):
            for name in ('left', 'right'):
                cwd = root / name
                cwd.mkdir()
                subprocess.run(['/usr/bin/git', 'init', '-q'], cwd=cwd, check=True)
                config = json.dumps(dict(id=name, provider='fx', cwd=str(cwd)))
                send(b'+\x1b[200~' + config.encode() + b'\x1b[201~\r')
                wait_for(f'{name} · Offline')
            request(b'ParallelFixture')
            send(b'y')
            wait_for('登録済み')
            send(b'o')
            wait_for('left (fx · Idle)', 'right (fx · Idle)')
            send(b'a')
            wait_for('自律実行確認 · y 全件承認のみ')
            send(b'yg')
            wait_for('left · Running', 'right · Running')
            send(b'p')
            wait_for('一時停止 · p 再開')
            (root / 'release').touch()
            wait_for('left · Review', 'right · Review', absent='報告案あり')
            send(b'p')
            wait_for('報告案あり', 'left · Done', 'right · Done')
            assert len((root / 'prompts.jsonl').read_text().splitlines()) == 3
            quit_app()


def test_auto_run(executable):
    for scenario in ('ok', 'fail', 'stale', 'cancel'):
        fail = scenario == 'fail'
        with tempfile.TemporaryDirectory(prefix='agent-desk-auto-run-') as directory:
            root = Path(directory).resolve()
            log = root / 'prompts.jsonl'
            with plan_tui(executable, root, MOCK_FAIL_AUDIT=str(int(fail)), MOCK_AUTO_CANCEL='1' if scenario == 'cancel' else '') as panel:
                send, wait_for, quit_app, _, request = panel
                request(b'AutoRunFixture')
                [parent] = log.read_text().splitlines()
                send(b'y')
                wait_for('提案作成済み')
                send(b'o')
                wait_for('coder (fx · Idle)', 'tester (fx · Idle)')
                for key, stage in [(b'a', '一括提案確認'), (b'y', '自律実行確認 · y 全件承認のみ'), (b'y', '自律実行を承認済み')]:
                    send(key)
                    wait_for(stage)
                    assert log.read_text().splitlines() == [parent], stage
                if scenario == 'stale':
                    [proposal] = (root / 'prop-review-tmp').glob('review.*/proposal.txt')
                    proposal.write_text('changed')
                    send(b'g')
                    wait_for('自律実行停止')
                    assert log.read_text().splitlines() == [parent]
                    quit_app()
                    continue
                send(b'g')
                if scenario == 'cancel':
                    wait_for('build · Running')
                    deadline = time.monotonic() + 5
                    while not (root / 'changed.rs').exists():
                        assert time.monotonic() < deadline
                        time.sleep(0.02)
                    send(b'x')
                    wait_for('build · Cancelled')
                    assert len(log.read_text().splitlines()) == 2
                    quit_app()
                    continue
                if fail:
                    wait_for('自律実行停止', absent='build · Done')
                else:
                    wait_for('報告案あり', 'Done')
                    send(b'b')
                    wait_for('BuildResult', 'AuditResult', cursor=True, absent='AGENTS')
                quit_app()

            [first, build, audit] = log.read_text().splitlines()
            assert first == parent
            for line, scope in [(build, 'ImplementScope'), (audit, 'AuditChild')]:
                _, cwd, prompt = json.loads(line)
                assert cwd == str(root) and 'AUTO_RESULT' in prompt and scope in prompt, prompt
            [saved] = (root / 'state').rglob('agents.json')
            states = {row['task']['id']: row['status'] for row in json.loads(saved.read_text())['tasks']}
            if fail:
                assert states['build'] != 'Done', states
            else:
                assert states == {'build': 'Done', 'audit': 'Done'}, states


def test_quick_tasks(executable):
    with tempfile.TemporaryDirectory(prefix='agent-desk-quick-tasks-') as directory:
        root = Path(directory).resolve()
        env = dict(fixture(root), MOCK_PANEL='1')
        (root / 'git').symlink_to('/usr/bin/git')
        workspace = root / 'workspace'
        workspace.mkdir()
        subprocess.run(['git', 'init', '-q'], cwd=workspace, env=env, check=True)
        (workspace / '.git/info/exclude').write_text('/prop-review-tmp/\n')
        log = root / 'prompts.jsonl'
        config = dict(id='owner', provider='fx', cwd=str(workspace))
        task = dict(id='build', title='QuickBuild', text='QuickTaskScope', agent='owner',
                    stage='実装', cwd=str(workspace))

        with tui(executable, root, env) as (send, wait_for, quit_app):
            wait_for('Ready', cursor=True)
            send(b'\x1b')
            wait_for(cursor=False)
            send(b'A')
            wait_for('AGENTS', 'o 起動')
            send(b'+\x1b[200~' + json.dumps(config).encode() + b'\x1b[201~\r')
            wait_for('owner · Offline')
            send(b't\x1b[200~' + json.dumps(task).encode() + b'\x1b[201~\r')
            wait_for('タスク保存')
            send(b'T')
            wait_for('TASKS', 'build · Ready')
            send(b'o')
            wait_for('Idle')
            send(b'\r')
            wait_for('build · Ready', 'QuickTaskScope')
            assert not log.exists()

            send(b'a')
            wait_for('提案確認')
            [proposal] = (workspace / 'prop-review-tmp').glob('review.*/proposal.txt')
            source = proposal.read_text()
            assert 'QuickTaskScope' in source and source.splitlines().count('Approval/Comment:') == 1, source
            result = proposal.with_name('proposal.review.txt')
            assert not result.exists() and not log.exists()
            send(b'y')
            wait_for('実装確認 · y 承認のみ', 'QuickTaskScope')
            assert result.read_text().strip() == source.replace('Approval/Comment:', 'Approval/Comment:Approved').strip()
            assert not log.exists()
            send(b'y')
            wait_for('承認済み・未送信')
            assert not log.exists()

            send(b'g')
            wait_for('build · Review')
            [(_, cwd, prompt)] = [json.loads(line) for line in log.read_text().splitlines()]
            assert cwd == str(workspace) and 'Task build · QuickBuild' in prompt and 'QuickTaskScope' in prompt, prompt
            assert (workspace / 'changed.rs').read_text() == 'OnlyInBuildWorkspace\n'
            quit_app()

        [saved] = (root / 'state').rglob('agents.json')
        [row] = json.loads(saved.read_text())['tasks']
        assert row['task']['id'] == 'build' and row['task']['review'] == proposal.parent.name, row


def test_recruit(executable):
    for only in (False, True):
        with tempfile.TemporaryDirectory(prefix='agent-desk-recruit-') as directory:
            root = Path(directory).resolve()
            env = dict(fixture(root), MOCK_PANEL='1')
            with tui(executable, root, env) as (send, wait_for, quit_app):
                wait_for('Ready', cursor=True)
                send(b'\x1b')
                wait_for(cursor=False)
                send(b'A')
                wait_for('AGENTS', '自動提案')
                send(b'm' if only else b'mm')
                wait_for('AGENTS · Team' if only else 'AGENTS · Auto')
                for reject in (True, False):
                    send(b'\x1b')
                    wait_for(absent='AGENTS')
                    send(b'i')
                    wait_for(cursor=True)
                    send(b'OnlyRecruitFixture\r' if only else b'RecruitFixture\r')
                    wait_for('計画あり')
                    send(b'\x1b')
                    wait_for(cursor=False)
                    send(b'AP')
                    wait_for('チーム計画', '新規担当 2 名', 'CodeScan', 'ReviewCheck')
                    if reject:
                        send(b'n')
                        wait_for('計画を破棄しました', '最初のエージェント')
                if not only:
                    [workspace] = (root / 'state').rglob('workspace-*')
                    blocked = workspace / 'agents.json'
                    blocked.mkdir()
                    send(b'y')
                    wait_for('登録失敗', '新規担当 2 名')
                    blocked.rmdir()
                send(b'y')
                wait_for('登録済み')
                if not only:
                    wait_for('scan · Ready', 'audit · Ready')
                    send(b'\x1b')
                wait_for('alpha · Offline', 'beta · Offline')
                quit_app()
            with tui(executable, root, env) as (send, wait_for, quit_app):
                wait_for('Ready', cursor=True)
                send(b'\x1b')
                wait_for(cursor=False)
                send(b'A')
                wait_for('alpha · Offline', 'beta · Offline')
                send(b'T')
                wait_for('タスクなし' if only else 'scan · Ready')
                quit_app()
            assert len((root / 'prompts.jsonl').read_text().splitlines()) == 2
            assert len((root / 'processes.jsonl').read_text().splitlines()) == 2


def test_team(executable):
    for mode in ('Team', 'Auto'):
        with tempfile.TemporaryDirectory(prefix='agent-desk-orchestration-') as directory:
            root = Path(directory).resolve()
            env = fixture(root)
            left, right = root / 'left', root / 'right'
            left.mkdir()
            right.mkdir()
            log = root / 'prompts.jsonl'

            def prompts():
                return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

            with tui(executable, root, env) as (send, wait_for, quit_app):
                wait_for('Ready', cursor=True)
                send(b'\x1b')
                wait_for(cursor=False)
                send(b'A')
                wait_for('AGENTS', 'Solo')
                for cwd in (left, right):
                    config = json.dumps(dict(id=cwd.name, provider='fx', cwd=str(cwd)))
                    send(b'+\x1b[200~' + config.encode() + b'\x1b[201~\r')
                    wait_for(f'{cwd.name} · Offline')
                    send(b'o')
                    wait_for(f'{cwd.name} · Idle')
                send(b'm')
                wait_for('Team')
                if mode == 'Auto':
                    send(b'm')
                    wait_for('Auto')
                assert prompts() == []
                send(b'\x1b')
                wait_for(absent='AGENTS')
                send(b'i')
                wait_for(cursor=True)
                text = f'{mode}Fixture'
                send(text.encode() + b'\r')
                if mode == 'Team':
                    wait_for('計画あり')
                else:
                    wait_for('AutoNaturalReply', 'Ready', absent='計画あり')
                wait_for(text, absent='依頼:')
                [parent] = prompts()
                assert parent[1] == str(root) and text in parent[2] and 'agent-desk-team' in parent[2], parent

                if mode == 'Team':
                    send(b'\x1b')
                    wait_for(cursor=False)
                    send(b'A')
                    wait_for('AGENTS')
                    send(b'P')
                    wait_for('チーム計画', 'scan', 'audit')
                    assert prompts() == [parent]
                    send(b'y')
                    wait_for('登録済み')
                    assert prompts() == [parent]
                    send(b'g')
                    wait_for('scan · Review', 'audit · Review')
                    send(b'\x1b')
                    wait_for('left · WaitingForReview', 'right · WaitingForReview')
                    sent = prompts()
                    assert len(sent) == 3, sent
                    assert {(cwd, child) for _, cwd, prompt in sent[1:]
                            for child in ('ScanChild', 'AuditChild') if child in prompt} == {
                                (str(left), 'ScanChild'), (str(right), 'AuditChild'),
                            }, sent
                    send(b':done scan OK\r')
                    wait_for('scan Done', 'left · Idle')
                    send(b':done audit OK\r')
                    wait_for('audit Done', 'right · Idle')
                    send(b'P')
                    wait_for('チーム計画')
                    send(b'b')
                    wait_for('❯ 親 scan への報告。', 'ScanResult', 'AuditResult', absent='AGENTS', cursor=True)
                    assert prompts() == sent
                    send(b'\x1b')
                    wait_for(cursor=False)
                    send(b'A')
                    wait_for('AGENTS · Solo')
                else:
                    sent = [parent]
                assert prompts() == sent
                quit_app()
            assert prompts() == sent
            with tui(executable, root, dict(env, REPLAY_PARENT='1'), '--session', parent[0]) as (_, wait_for, quit_app):
                wait_for('RestoredReply', text, absent='依頼:')
                wait_for('RestoredReply', absent='agent-desk-team')
                quit_app()
            assert prompts() == sent


if __name__ == '__main__':
    executable = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/agent-desk').resolve()
    test_workers(executable)
    print('mock fx agent workers: OK')
    test_panel(executable)
    print('mock fx AGENTS panel: OK')
    test_quick_plan(executable)
    print('mock quick plan: OK')
    test_auto_parallel(executable)
    test_auto_run(executable)
    print('mock fx autonomous execution: OK')
    test_quick_tasks(executable)
    print('mock fx quick tasks: OK')
    test_recruit(executable)
    print('mock agent registration: OK')
    test_team(executable)
    print('mock fx Team and Auto orchestration: OK')
