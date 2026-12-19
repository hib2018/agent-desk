import codecs
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unicodedata


MOCK_FX = r'''
import json, os, sys, time
from pathlib import Path

if 'ask' in sys.argv[1:]:
    assert '--no-save' in sys.argv and 'first_call_tool_choice=none' in sys.argv and 'max_agent_steps=1' in sys.argv
    assert json.load(sys.stdin) == {'quote': 'source', 'question': 'What does it mean?'}
    assert Path.cwd().name.startswith('agent-desk-sticky-')
    with (Path(os.environ['XDG_STATE_HOME']).parent / 'sticky-calls').open('a') as log:
        log.write('called\n')
    print(json.dumps({'exit_code': 0, 'final_output': 'Sticky answer\nSecond line'}))
    sys.exit()
if sys.argv[1:] == ['usage', '--json']:
    print('{}')
    sys.exit()
if sys.argv[1:] == ['session', 'fork', '--id', 'parent', '--json']:
    print(json.dumps(dict(kind='session_fork', source_id='parent', fork_id='child', files_complete=True)))
    sys.exit()
assert sys.argv[1] == 'acp'
Path('mock-started').touch()

def emit(**payload):
    print(json.dumps(dict(jsonrpc='2.0', **payload)), flush=True)

status_turn = 0
current_model = 'model-a'

def model_config():
    return {'configOptions': [{'id': 'model', 'type': 'select', 'currentValue': current_model,
        'options': [{'value': mid} for mid in ['model-a', 'model-b', 'model-rejected']]}]}

for line in sys.stdin:
    req = json.loads(line)
    method = req['method']
    if method == 'session/set_config_option':
        assert os.environ.get('MOCK_MODELS')
        params = req['params']
        assert params['sessionId'] == 'parent' and params['configId'] == 'model'
        with open('model-changes', 'a') as log:
            log.write(params['value'] + '\n')
        if params['value'] == 'model-rejected':
            emit(id=req['id'], error=dict(code=-32602, message='model not available'))
        else:
            current_model = params['value']
            emit(id=req['id'], result=model_config())
        continue
    if method == 'session/new':
        Path('new-session').touch()
    if method == 'session/load':
        sid = req['params']['sessionId']
        with open('loaded', 'a') as log:
            log.write(sid + '\n')
        assert sid in ('parent', 'child', 'initial')
        messages = [('source', 'source text'), ('tail', 'tail text')]
        if os.environ.get('MOCK_REVIEW'):
            prompt = json.loads(Path('prompts').read_text())['prompt'][0]['text']
            emit(method='session/update', params=dict(sessionId=sid, update=dict(
                sessionUpdate='user_message_chunk', messageId='req', content=dict(type='text', text=prompt))))
            messages = [('reply', 'replayed ' + sid)]
        if os.environ.get('MOCK_COPY'):
            messages = [('source', '日本語 **太字**'), ('tail', '# 見出し\n\n`raw`')]
        for message_id, text in messages:
            emit(method='session/update', params=dict(sessionId=sid, update=dict(
                sessionUpdate='agent_message_chunk', messageId=message_id, content=dict(type='text', text=text))))
    if method == 'session/prompt':
        with open('prompts', 'a') as log:
            log.write(json.dumps(req['params']) + '\n')
        if os.environ.get('MOCK_REVIEW') == 'reject':
            emit(id=req['id'], error=dict(code=-32000, message='review rejected'))
            continue
        review = os.environ.get('MOCK_REVIEW')
        if review in ('diff', 'cancel'):
            Path('a-tracked.txt').write_text('turn-change\n')
            Path('b-new.txt').write_text('turn-addition\n')
        if review in ('implement', 'revise', 'chain', 'diff', 'cancel'):
            emit(method='session/update', params=dict(sessionId=req['params']['sessionId'], update=dict(
                sessionUpdate='agent_message_chunk', content=dict(type='text', text='review reply'))))
        if review == 'cancel':
            cancel = json.loads(sys.stdin.readline())
            assert cancel['method'] == '$/cancel_request' and cancel['params']['id'] == req['id']
            emit(id=req['id'], result={'stopReason': 'cancelled'})
            continue
        if os.environ.get('MOCK_STATUS'):
            status_turn += 1
            if status_turn == 2:
                emit(id=req['id'], error=dict(code=-32000, message='private failure details'))
                continue
            sid = req['params']['sessionId']
            emit(id=500, method='session/request_permission', params=dict(sessionId=sid,
                toolCall=dict(toolCallId='sample', title='private tool details'),
                options=[dict(optionId='once', name='Yes', kind='allow_once')]))
            response = json.loads(sys.stdin.readline())
            if status_turn == 1:
                assert response['result']['outcome'] == {'outcome': 'selected', 'optionId': 'once'}
                for text in ['one chunk', 'another chunk']:
                    emit(method='session/update', params=dict(sessionId=sid, update=dict(
                        sessionUpdate='agent_message_chunk', content=dict(type='text', text=text))))
            else:
                assert response['method'] == '$/cancel_request'
                response = json.loads(sys.stdin.readline())
                assert response['result']['outcome'] == {'outcome': 'cancelled'}
                emit(id=req['id'], result={'stopReason': 'cancelled'})
                continue
        if os.environ.get('MOCK_NOTE_TURN'):
            for marker, text in [('note-open', 'reply during edit'), ('note-finish', 'reply complete')]:
                deadline = time.monotonic() + 8
                while not Path(marker).exists():
                    assert time.monotonic() < deadline, marker
                    time.sleep(0.02)
                emit(method='session/update', params=dict(sessionId=req['params']['sessionId'], update=dict(
                    sessionUpdate='agent_message_chunk', content=dict(type='text', text=text + '\n'))))
    sessions = [{'sessionId': 'parent', 'cwd': os.getcwd(), 'title': 'Parent'}]
    if os.environ.get('MOCK_REVIEW'):
        sessions.append({'sessionId': 'initial', 'cwd': os.getcwd(), 'title': 'Original'})
    if any(Path(os.environ['XDG_STATE_HOME'], 'agent-desk').glob('workspace-*/fx/child.branch.json')):
        sessions.append({'sessionId': 'child', 'cwd': os.getcwd(), 'title': 'Child'})
    result = {
        'initialize': {'protocolVersion': 1, 'agentCapabilities': {'loadSession': True, 'sessionCapabilities': {'list': {}}}},
        'session/new': {'sessionId': 'initial'},
        'session/list': {'sessions': sessions},
        'session/load': {},
        'session/prompt': {'stopReason': 'end_turn'},
    }[method]
    if os.environ.get('MOCK_MODELS') and method in ('session/new', 'session/load'):
        result.update(model_config())
    if os.environ.get('MOCK_MODELS') and method == 'session/prompt':
        assert current_model == 'model-b'
    emit(id=req['id'], result=result)
'''


MOCK_REX = r"""
import json, os, sys
from pathlib import Path

args = sys.argv[1:]
assert args[:3] == ['--autostart=false', '--timeout', '2s']
args = args[3:]
if args == ['block', 'inspect', 'block:parent', '--json']:
    print(json.dumps({'session_id': 'session:fixture', 'block': {'window_id': 'window:parent'}}))
elif 'session.new_layer' in args:
    request = json.loads(args[-1])
    assert request['window_id'] == 'window:parent' and request['focus']
    block = request['layout']['block']
    opts = block['options']
    assert block['label'] == 'agent-desk Note' and opts['cwd'] == os.getcwd()
    assert opts['command'] == [os.path.join(os.environ['PATH'], 'nvim'), '--cmd', 'set nomodeline noexrc', '--', '.agent-desk-note.md']
    Path('note-open').touch()
    print(json.dumps({'block_ids': ['block:note']}))
elif args[:2] == ['block', 'ls']:
    blocks = [{'block_id': 'block:note', 'window_id': 'window:parent'}] if not Path('note-closed').exists() else []
    print(json.dumps({'blocks': blocks}))
elif 'block.close' in args:
    Path('note-forced-close').touch()
    print('{}')
else:
    assert args[:9] == ['window', 'new', '-s', 'session:fixture', 'agent-desk 分岐', '-c', os.getcwd(), '--shell=none', '--json'], args
    assert args[9] == '--' and args[11:] == ['--tui', '--session', 'child'], args
    Path('rex-command').write_text(json.dumps(args[10:]))
    if os.environ.get('MOCK_REX_FAIL') == '1':
        sys.exit('mock failure')
    print(json.dumps({'window_id': 'window:child'}))
"""


def test_fork_draft(executable, sticky=False, rex=False, target=None, note=False, copy=False, status=False, models=False, review=False):
    with tempfile.TemporaryDirectory(prefix='agent-desk-fork-') as directory:
        root = Path(directory)
        mock = root / 'fx'
        mock.write_text(f'#!{sys.executable}\n' + MOCK_FX)
        mock.chmod(0o700)
        if review:
            (root / 'git').symlink_to(shutil.which('git'))
            subprocess.run(['git', 'init', '-q'], cwd=root, check=True)
            (root / '.git/info/exclude').write_text('/prop-review-tmp/\n/prompts\n/state/\n/git\n')
            if review in ('diff', 'cancel'):
                tracked = root / 'a-tracked.txt'
                tracked.write_text('index-version\n')
                subprocess.run(['git', 'add', '-f', tracked.name], cwd=root, check=True)
                tracked.write_text('dirty-before\n')
            folder = root / 'prop-review-tmp/review.123'
            folder.mkdir(parents=True)
            proposal = folder / 'proposal.txt'
            source = 'Check panel\nApproval/Comment:\n\nAdd tests\nApproval/Comment:\n\n'
            if review == 'revise':
                source = source.replace('Check panel', 'Check panel ' + '長い提案' * 240 + ' ENDDETAIL')
            proposal.write_text(source)
            if review == 'revise':
                (folder / 'request.txt').write_text('$prop-review 画面をもっと読みやすく整えてほしい\n補足')
                (folder / 'title.txt').write_text('表示の改善')
        if rex:
            mock_rex = root / 'rex'
            mock_rex.write_text(f'#!{sys.executable}\n' + MOCK_REX)
            mock_rex.chmod(0o700)
        if note:
            mock_nvim = root / 'nvim'
            mock_nvim.write_text(f'#!{sys.executable}\nraise AssertionError("Neovim must be launched in Rex")\n')
            mock_nvim.chmod(0o700)
            (root / '.agent-desk-note.md').write_text('## Original note\n- **Note item**\n')
        if copy:
            mock_copy = root / 'pbcopy'
            mock_copy.write_text(f'#!{sys.executable}\nimport sys\nfrom pathlib import Path\nPath("clipboard").write_bytes(sys.stdin.buffer.read())\n')
            mock_copy.chmod(0o700)
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 28, 76 if review == 'chain' else 145, 0, 0))
        # PATH を偽の fx のみにして、失敗時も本物のモデルに接続しない。
        try:
            launch = [str(executable), '--tui']
            if target:
                launch += ['--session', target]
            process = subprocess.Popen(launch, cwd=root,
                stdin=slave, stdout=slave, stderr=slave,
                env={**os.environ, 'PATH': directory, 'XDG_STATE_HOME': str(root / 'state'), 'TERM': 'xterm-256color',
                    'TERM_PROGRAM': 'rex' if rex else 'test', 'REX_BLOCK': 'block:parent' if rex else '',
                    'MOCK_REVIEW': review or '', 'MOCK_REX_FAIL': str(int(rex == 'fail')), 'MOCK_NOTE_TURN': '1' if note else '', 'MOCK_COPY': '1' if copy else '', 'MOCK_STATUS': '1' if status else '', 'MOCK_MODELS': '1' if models else ''})
        finally:
            os.close(slave)
        decoder = codecs.getincrementaldecoder('utf-8')()
        token_pattern = re.compile(r'\x1b\][^\x1b\x07]*(?:\x1b\\|\x07)|\x1b\[[0-?]*[ -/]*[@-~]|\x1b(?![\[\]]).|[^\x1b]')
        statuses = []
        pending, x, y, cells = '', 1, 1, {}
        cursor_visible = False

        def wait_for(ready, timeout=5):
            nonlocal pending, x, y, cursor_visible
            deadline = time.monotonic() + timeout
            while True:
                screen = '\n'.join(''.join(cells.get((row, col), ' ') for col in range(1, 146)) for row in range(1, 29))
                if ready(screen):
                    return
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise AssertionError(screen)
                if not select.select([master], [], [], min(0.1, remaining))[0]:
                    continue
                pending += decoder.decode(os.read(master, 65536))
                end = 0
                while (token := token_pattern.match(pending, end)) is not None:
                    end = token.end()
                    value = token[0]
                    if position := re.fullmatch(r'\x1b\[(\d*);?(\d*)H', value):
                        y, x = (int(item or '1') for item in position.groups())
                    elif value.startswith('\x1b]7501;'):
                        statuses.append(value[7:-2])
                    elif value == '\x1b[2J':
                        cells.clear()
                    elif value in ('\x1b[?25l', '\x1b[?25h'):
                        cursor_visible = value.endswith('h')
                    elif len(value) == 1 and value.isprintable():
                        # 全角文字を半角で上書きすると、元の後半セルは空白に戻る。
                        if cells.get((y, x + 1)) == '':
                            cells.pop((y, x + 1))
                        cells[y, x] = value
                        x += 1
                        if unicodedata.east_asian_width(value) in ('W', 'F'):
                            cells[y, x] = ''
                            x += 1
                pending = pending[end:]

        def send(keys):
            os.write(master, keys)

        def escape():
            send(b'\x1b')
            wait_for(lambda _: not cursor_visible)

        try:
            wait_for(lambda screen: 'Ready' in screen and cursor_visible)
            assert (root / 'mock-started').exists()
            if review in ('diff', 'cancel'):
                escape()
                send(b'r\r')
                wait_for(lambda screen: 'Check panel' in screen)
                send(b'ajas\r')
                wait_for(lambda screen: '実装依頼' in screen)
                send(b'y\rs')
                if review == 'cancel':
                    wait_for(lambda screen: 'review reply' in screen)
                    send(b'\x18')  # Ctrl-X
                notice = '途中の差分を確認' if review == 'cancel' else '提案を紐づけました'
                wait_for(lambda screen: notice in ''.join(screen.split()))
                tracked.write_text('later-edit\n')
                (root / 'b-new.txt').unlink()
                send(b'R')
                wait_for(lambda screen: '動作未確認' in screen and 'Add tests' in screen)
                send(b't')
                state = '中止' if review == 'cancel' else '完了'
                wait_for(lambda screen: f'ターン差分·{state}' in ''.join(screen.split()) and '同時編集' in screen)
                wait_for(lambda screen: 'a-tracked.txt' in screen and '-dirty-before' in screen and '+turn-change' in screen
                         and 'index-version' not in screen and 'later-edit' not in screen)
                send(b'\x1b[6~' * 4)
                wait_for(lambda screen: 'b-new.txt' in screen and '+turn-addition' in screen)
                send(b'\x1b')
                wait_for(lambda screen: '項目02' in ''.join(screen.split()) and '動作未確認' in screen)
                assert len((root / 'prompts').read_text().splitlines()) == 1
            elif review == 'chain':
                prompts = root / 'prompts'
                escape()
                send(b'r\r')
                wait_for(lambda screen: 'Check panel' in screen)
                send(b'rjcadd coverage\rs\r')
                wait_for(lambda screen: '改訂依頼' in screen)
                assert not prompts.exists()
                send(b'y\rs')
                wait_for(lambda screen: '提案を紐づけました' in ''.join(screen.split()))
                revised = folder.parent / 'review.456'
                revised.mkdir()
                (revised / 'proposal.txt').write_text('Add coverage\nApproval/Comment:\n')
                send(b'r\r')
                wait_for(lambda screen: 'Add coverage' in screen and '未確認1' in ''.join(screen.split()))
                send(b'as\r')
                wait_for(lambda screen: '実装依頼' in screen)
                assert len(prompts.read_text().splitlines()) == 1
                send(b'y\rs')
                wait_for(lambda screen: len(list((root / 'state/agent-desk').glob('workspace-*/fx/*.turn-*.json'))) == 2)
                send(b'R')
                wait_for(lambda screen: '動作未確認' in screen and 'Add coverage' in screen)
                send(b'vtests passed\rq')
                wait_for(lambda screen: cursor_visible and 'tests passed' in screen and 'Add coverage' in screen)
                first, second = [json.loads(line) for line in prompts.read_text().splitlines()]
                assert first['sessionId'] == second['sessionId'] == 'initial'
                assert first['prompt'][0]['text'].startswith('改訂依頼: prop-review-tmp/review.123/')
                text = second['prompt'][0]['text']
                assert text.startswith('実装依頼: prop-review-tmp/review.456/')
                assert '[承認済み] Add coverage' in text and 'Check panel' not in text
            elif review:
                prompts = root / 'prompts'
                send(b'keep draft')
                wait_for(lambda screen: 'keep draft' in screen)
                escape()
                send(b'r')
                title = '表示の改善' if review == 'revise' else 'review.123'
                wait_for(lambda screen: title in screen)
                send(b'\r')
                wait_for(lambda screen: title in screen and screen.count('Check panel') == 1 and 'Add tests' not in screen)
                if review == 'revise':
                    wait_for(lambda screen: 'PgUp/PgDn' in screen and 'ENDDETAIL' not in screen)
                    send(b'\x1b[6~' * 15)
                    wait_for(lambda screen: 'ENDDETAIL' in screen)
                send(b'ajas\r' if review == 'implement' else b'axrjcfix wording\rs\r')
                wait_for(lambda screen: 'この会話で続ける' in ''.join(screen.split()))
                assert not prompts.exists()
                send(b'y')
                wait_for(lambda screen: '宛先:initial' in ''.join(screen.split()))
                send(b'\x1b')
                wait_for(lambda screen: 'この会話で続ける' in ''.join(screen.split()))
                send(b'ytry narrow layout\r')
                wait_for(lambda screen: '送信確認' in ''.join(screen.split()))
                if review == 'revise':
                    send(b'\x1b[6~' * 12)
                wait_for(lambda screen: 'try narrow layout' in screen)
                assert not prompts.exists()
                if review == 'implement':
                    proposal.write_text(source.replace('panel', 'other'))
                    send(b's')
                    wait_for(lambda screen: '提案が変わりました' in ''.join(screen.split()))
                    assert not prompts.exists()
                    proposal.write_text(source)
                    send(b'\r')
                    wait_for(lambda screen: '送信確認' in ''.join(screen.split()))
                send(b's')
                if review == 'reject':
                    wait_for(lambda screen: '依頼を再確認' in ''.join(screen.split()) and 'keep draft' in screen)
                    send(b'r')
                    wait_for(lambda screen: '送信できません' in ''.join(screen.split()) and 'try narrow layout' in screen)
                    send(b'\r\r')
                    wait_for(lambda screen: '送信確認' in ''.join(screen.split()))
                else:
                    wait_for(lambda screen: '提案を紐づけました' in ''.join(screen.split()) and 'keep draft' in screen)
                    send(b'R')
                    wait_for(lambda screen: '動作未確認' in ''.join(screen.split()) and '2/2' in ''.join(screen.split()))
                    send(b'kvmanual check passed\r')
                    wait_for(lambda screen: 'manual check passed' in screen and '1/2' in ''.join(screen.split()))
                    send(b'd')
                    wait_for(lambda screen: '仕様差分·AEL' in ''.join(screen.split()))
                    send(b'R')
                    wait_for(lambda screen: 'manual check passed' in screen and '1/2' in ''.join(screen.split()))
                    send(b'a')
                    wait_for(lambda screen: 'アクティビティ' in ''.join(screen.split()))
                    send(b'R')
                    wait_for(lambda screen: 'manual check passed' in screen and '1/2' in ''.join(screen.split()))
                    send(b'q')
                    wait_for(lambda screen: cursor_visible and 'manual check passed' in screen)
                    send(b'\x1b[A' * (40 if review == 'revise' else 9))
                    wait_for(lambda screen: 'keep draft' in screen)
                    escape()
                    send(b's')
                    wait_for(lambda screen: 'Original' in screen)
                    send(b'j\r\r')
                    wait_for(lambda screen: 'replayed parent' in screen and cursor_visible)
                    escape()
                    send(b'R')
                    wait_for(lambda screen: '未紐づけ' in ''.join(screen.split()))
                    send(b's')
                    wait_for(lambda screen: 'Original' in screen)
                    send(b'jj\r')
                    wait_for(lambda screen: 'replayed initial' in screen and cursor_visible)
                    escape()
                    send(b'R')
                    wait_for(lambda screen: 'manual check passed' in screen)
                    send(b'\x1b')
                    wait_for(lambda screen: 'manual check passed' not in screen)
                    proposal.write_text(source.replace('panel', 'other'))
                    send(b'R')
                    wait_for(lambda screen: '未紐づけ' in ''.join(screen.split()))
                if review == 'reject':
                    assert not list((root / 'state/agent-desk').glob('workspace-*/fx/*.turn-*.json'))
                [sent] = [json.loads(line) for line in prompts.read_text().splitlines()]
                text = sent['prompt'][0]['text']
                assert sent['sessionId'] == 'initial' and 'keep draft' not in text and 'try narrow layout' in text
                assert 'review.123' in text and 'Check panel' in text
                if review == 'implement':
                    assert text.startswith('実装依頼') and '[承認済み] Add tests' in text
                else:
                    assert text.startswith('改訂依頼') and 'fix wording' in text
                    assert '[却下] Check panel' in text and '[変更依頼] Add tests' in text
            elif models:
                wait_for(lambda screen: all(label in ''.join(screen.split()) for label in (
                    'Mモデル', 'Codex利用枠・残り', '5時間', '週間', '保存済みコメントを一括送信', 'Ctrl+C×2終了')))
                wait_for(lambda screen: 'tail text' in screen and cursor_visible)
                send(b'keep this draft')
                wait_for(lambda screen: 'keep this draft' in screen)
                escape()
                send(b'M')
                wait_for(lambda screen: '現在:model-a' in ''.join(screen.split()) and 'model-b' in screen)
                send(b'j\r')
                wait_for(lambda screen: '現在:model-b' in ''.join(screen.split()))
                send(b'j\r')
                wait_for(lambda screen: 'model not available' in screen)
                assert '現在:model-b' in ''.join(''.join(cells.get((row, col), '') for row in range(1, 29) for col in range(1, 146)).split())
                assert (root / 'model-changes').read_text().splitlines() == ['model-b', 'model-rejected']
                assert (root / 'loaded').read_text().splitlines() == ['parent']
                assert not (root / 'prompts').exists()
                send(b'\x1b')
                wait_for(lambda screen: 'モデル · fx' not in screen and 'model-rejected' not in screen)
                send(b'i')
                wait_for(lambda screen: 'keep this draft' in screen and cursor_visible)
                send(b'\r')
                prompts = root / 'prompts'
                wait_for(lambda _: prompts.exists() and prompts.stat().st_size > 0)
                [sent] = [json.loads(line) for line in prompts.read_text().splitlines()]
                assert sent['sessionId'] == 'parent' and sent['prompt'][0]['text'] == 'keep this draft'
            elif status:
                send(b'private prompt\r')
                wait_for(lambda screen: 'private tool details' in screen)
                send(b'1\r')
                wait_for(lambda screen: 'another chunk' in screen and 'Ready' in screen)
                send(b'fail\r')
                wait_for(lambda screen: 'private failure details' in screen)
                send(b'\r')
                wait_for(lambda screen: 'private tool details' in screen)
                send(b'\x1b')
                wait_for(lambda screen: 'Cancelled' in screen and 'private tool details' not in screen)
                expected = ['idle', 'working', 'blocked:kind=permission', 'working', 'done',
                            'working', 'error', 'working', 'blocked:kind=permission', 'idle'] if rex else []
                assert statuses == [f'state={state}:app=agent-desk' for state in expected], statuses
            elif copy:
                clipboard = root / 'clipboard'
                send(b'draft Y stays')
                wait_for(lambda screen: 'draft Y stays' in screen)
                assert not clipboard.exists()
                escape()
                send(b'Y')
                wait_for(lambda screen: 'クリップボードにコピーしました' in ''.join(screen.split()))
                assert clipboard.read_bytes() == '# 見出し\n\n`raw`'.encode()
                send(b'k\r')
                wait_for(lambda screen: '日本語' in screen and '見出し' not in screen)
                send(b'vlY')
                wait_for(lambda _: clipboard.read_bytes() == '日本'.encode())
                send(b'i')
                wait_for(lambda screen: 'draft Y stays' in screen and cursor_visible)
                assert not (root / 'prompts').exists()
            elif note:
                send(b'check ongoing note edit\r')
                wait_for(lambda screen: 'thinking' in ''.join(screen.split()))
                escape()
                send(b'n')
                wait_for(lambda screen: 'Original note' in screen and '## Original' not in screen and '• Note item' in screen)
                send(b'e')
                if rex:
                    wait_for(lambda screen: (root / 'note-open').exists() and 'reply during edit' in screen)
                    (root / '.agent-desk-note.md').write_text('Saved **during** response\n')
                    wait_for(lambda screen: 'Saved during response' in screen)
                else:
                    wait_for(lambda screen: '応答が終わってからNoteを編集してください' in ''.join(screen.split()))
                    (root / 'note-open').touch()
                (root / 'note-finish').touch()
                wait_for(lambda screen: 'reply complete' in screen)
                if not rex:
                    send(b'\x1b[5~')
                wait_for(lambda screen: 'Ready' in screen)
            elif target:
                assert not (root / 'new-session').exists()
                assert (root / 'loaded').read_text().splitlines() == [target]
                wait_for(lambda screen: 'tail text' in screen and cursor_visible)
                assert not (root / 'prompts').exists()
            else:
                escape()
                send(b's')
                wait_for(lambda screen: 'Parent' in screen)
                send(b'j\r')
                wait_for(lambda screen: 'tail text' in screen and cursor_visible)
                escape()
                if rex:
                    send(b'kf')
                    wait_for(lambda screen: 's から開き直せます' in screen if rex == 'fail' else '別タブで開きました' in screen)
                    assert json.loads((root / 'rex-command').read_text()) == [str(executable), '--tui', '--session', 'child']
                    assert (root / 'loaded').read_text().splitlines() == ['parent']
                    assert list((root / 'state/agent-desk').glob('workspace-*/fx/child.branch.json'))
                    assert not (root / 'prompts').exists()
                elif sticky:
                    send(b'k\r')
                    wait_for(lambda screen: 'source text' in screen and 'tail text' not in screen)
                    send(b'vlllll\r')
                    wait_for(lambda screen: 'source' in screen and 'z:' in screen)
                    send(b'y')
                    wait_for(lambda screen: '> source' in screen and cursor_visible)
                    assert not (root / 'prompts').exists()
                    escape()
                    send(b'z')
                    wait_for(lambda screen: '質問入力' in screen)
                    send(b'What does it mean?\r')
                    wait_for(lambda screen: 'Sticky answer' in screen and 'Second line' in screen)
                    send(b'\ry')
                    wait_for(lambda screen: cursor_visible and 'Sticky answer' in screen)
                    assert not (root / 'prompts').exists()
                    assert (root / 'sticky-calls').read_text().splitlines() == ['called']
                    [saved] = (root / 'state/agent-desk').glob('workspace-*/fx/parent.sticky.json')
                    assert saved.is_file() and 'Sticky answer' in saved.read_text()
                    send(b'\r')
                    prompts = root / 'prompts'
                    wait_for(lambda _: prompts.exists() and prompts.stat().st_size > 0)
                    [sent] = [json.loads(line) for line in prompts.read_text().splitlines()]
                    assert sent['sessionId'] == 'parent', sent
                    assert sent['prompt'][0]['text'] == '> source\n\n> source\n\n質問: What does it mean?\n\n回答:\n> Sticky answer\n> Second line\n\n', sent
                else:
                    send(b'kf')
                    wait_for(lambda screen: 'tail text' in screen and cursor_visible)
                    prompts = root / 'prompts'
                    send(b'\r')
                    escape()
                    send(b'uiunsent')
                    wait_for(lambda screen: 'unsent' in screen and cursor_visible)
                    escape()
                    send(b's')
                    wait_for(lambda screen: 'Child' in screen and '分岐元の発言へ' in ''.join(screen.split()))
                    assert (root / 'loaded').read_text().splitlines() == ['parent', 'child']
                    send(b'kh')
                    wait_for(lambda screen: 'Parent' in screen and 'Child' not in screen and '▶' in screen)
                    send(b'/chiLD\r')
                    wait_for(lambda screen: 'Child' in screen and 'Parent' not in screen)
                    send('t別案 API\r'.encode())
                    saved = next((root / 'state/agent-desk').glob('workspace-*/fx')) / 'child.title'
                    wait_for(lambda screen: saved.exists() and '別案API' in ''.join(screen.split()))
                    assert saved.read_text() == '別案 API'
                    send(b'\x1b')
                    wait_for(lambda screen: '別案API' not in ''.join(screen.split()))
                    send(b's')
                    wait_for(lambda screen: '別案API' in ''.join(screen.split()))
                    send(b't\x1b[200~bad\nname\x1b[201~\r')
                    wait_for(lambda screen: '240バイト' in ''.join(screen.split()))
                    assert saved.read_text() == '別案 API'
                    send(b'\x1b')
                    wait_for(lambda screen: '240バイト' not in ''.join(screen.split()))
                    send(b'/missing\r\r')
                    wait_for(lambda screen: '該当なし' in ''.join(screen.split()))
                    send(b'\x1b')
                    wait_for(lambda screen: 'Parent' in screen)
                    send(b'/api\r')
                    wait_for(lambda screen: '別案API' in ''.join(screen.split()) and 'Parent' not in screen)
                    send(b'u')
                    wait_for(lambda screen: '入力・コメントを破棄' in ''.join(screen.split()))
                    assert (root / 'loaded').read_text().splitlines() == ['parent', 'child']
                    send(b'\r')
                    wait_for(lambda screen: 'source text' in screen and 'tail text' not in screen)
                    assert (root / 'loaded').read_text().splitlines() == ['parent', 'child', 'parent']
                    assert not prompts.exists(), '空の下書きで session/prompt が送信された'
                    send(b'vlllllf')
                    wait_for(lambda screen: 'tail text' in screen and cursor_visible)
                    send(b'explicit request\r')
                    wait_for(lambda _: prompts.exists() and prompts.stat().st_size > 0)
                    [sent] = [json.loads(line) for line in prompts.read_text().splitlines()]
                    assert sent['sessionId'] == 'child'
                    assert sent['prompt'][0]['text'] == 'explicit request'
            send(b'\x03\x03')
            deadline = time.monotonic() + 3
            while process.poll() is None and time.monotonic() < deadline:
                if select.select([master], [], [], 0.1)[0]:
                    try:
                        os.read(master, 65536)
                    except OSError:
                        break
            assert process.wait(timeout=1) == 0
            assert not (root / 'note-forced-close').exists()
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            os.close(master)


if __name__ == '__main__':
    executable = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/agent-desk').resolve()
    test_fork_draft(executable)
    test_fork_draft(executable, sticky=True)
    print('引用返信・付箋の単発回答・下書き転記: OK')
    print('引用なしの分岐・分岐元への復帰・明示的な送信: OK')
    test_fork_draft(executable, rex=True)
    test_fork_draft(executable, rex='fail')
    test_fork_draft(executable, target='child')
    print('Rex 別タブ起動・失敗時の分岐保持・子セッションの直接読込: OK')
    test_fork_draft(executable, rex=True, note=True)
    test_fork_draft(executable, note=True)
    print('応答中の Rex Note 編集・保存反映・Rex 外の編集制限: OK')
    test_fork_draft(executable, target='parent', copy=True)
    print('発言の Markdown 原文・日本語の選択範囲をコピー: OK')
    test_fork_draft(executable, rex=True, status=True)
    test_fork_draft(executable, status=True)
    print('Rex OSC 7501 の状態遷移・中止・Rex 外で送信なし: OK')
    test_fork_draft(executable, target='parent', models=True)
    print('モデル切替・失敗時の保持・下書きとセッションの維持: OK')
    test_fork_draft(executable, review='revise')
    test_fork_draft(executable, review='implement')
    test_fork_draft(executable, review='reject')
    test_fork_draft(executable, review='chain')
    print('提案レビューの改訂・実装依頼、差し替え拒否、下書き保護: OK')
    test_fork_draft(executable, review='diff')
    test_fork_draft(executable, review='cancel')
    print('R → t で完了・中止時の編集済みファイルと新規ファイルの差分を確認: OK')
