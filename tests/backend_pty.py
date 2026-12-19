import codecs
import fcntl
import os
from pathlib import Path
import pty
import re
import select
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
import sys


def read():
    return json.loads(sys.stdin.readline())


def emit(**payload):
    print(json.dumps(dict(jsonrpc='2.0', **payload)), flush=True)


def prompt(text):
    request = read()
    assert request['method'] == 'session/prompt', request
    assert request['params'] == {
        'sessionId': 'fixture', 'prompt': [{'type': 'text', 'text': text}],
    }, request
    return request['id']


def reply(text):
    emit(method='session/update', params=dict(sessionId='fixture', update=dict(
        sessionUpdate='agent_message_chunk', content=dict(type='text', text=text + '\n'))))


if sys.argv[1:] == ['usage', '--json']:
    print('{}')
    sys.exit()
assert sys.argv[1:] == ['acp', '--auto'], sys.argv
for method, result in [('initialize', {'protocolVersion': 1}),
                       ('session/new', {'sessionId': 'fixture'})]:
    request = read()
    assert request['method'] == method, request
    emit(id=request['id'], result=result)

case = os.environ['MOCK_CASE']
request_id = prompt('first prompt')
if case == 'disconnect':
    reply('MockBeforeDisconnect')
    sys.exit()
if case == 'permission':
    emit(id='perm-1', method='session/request_permission', params=dict(sessionId='fixture',
        toolCall=dict(toolCallId='sample', title='mock operation'),
        options=[dict(optionId='once', name='Allow once', kind='allow_once')]))
else:
    assert case == 'cancel', case
    reply('MockStarted')

cancel = read()
assert cancel == {'jsonrpc': '2.0', 'method': '$/cancel_request', 'params': {'id': request_id}}, cancel
if case == 'permission':
    response = read()
    assert response == {'jsonrpc': '2.0', 'id': 'perm-1',
                        'result': {'outcome': {'outcome': 'cancelled'}}}, response
emit(id=request_id, result={'stopReason': 'cancelled'})
next_id = prompt('next prompt')
reply('MockComplete')
emit(id=next_id, result={'stopReason': 'end_turn'})
assert not sys.stdin.readline()
'''


def test_cli(executable, root, env, case):
    result = subprocess.run([executable], cwd=root, env=env, text=True, capture_output=True,
                            input='first prompt\nnext prompt\n' if case == 'permission' else 'first prompt\n',
                            timeout=8)
    if case == 'permission':
        assert result.returncode == 0, result.stderr
        assert '権限確認には端末が必要です' in result.stderr, result.stderr
        assert 'MockComplete' in result.stdout, result.stdout
    else:
        assert result.returncode == 1, result
        assert 'MockBeforeDisconnect' in result.stdout, result.stdout
        assert 'fxがsession/prompt完了前に終了' in result.stderr, result.stderr


def test_cancel(executable, root, env):
    master, slave = pty.openpty()
    process = None
    decoder = codecs.getincrementaldecoder('utf-8')()
    tokens = re.compile(r'\x1b\][^\x1b\x07]*(?:\x1b\\|\x07)|\x1b\[[0-?]*[ -/]*[@-~]|\x1b(?![\[\]]).|[^\x1b]')
    pending, row, col, cells = '', 1, 1, {}

    def wait_for(*texts):
        nonlocal pending, row, col
        deadline = time.monotonic() + 8
        # shortcut: ratatui の差分描画だけを復元し、別の端末制御が必要になったら見直す。
        while True:
            screen = '\n'.join(''.join(cells.get((y, x), ' ') for x in range(1, 146)) for y in range(1, 29))
            if all(text in screen for text in texts):
                return
            remaining = deadline - time.monotonic()
            assert remaining > 0 and select.select([master], [], [], remaining)[0], screen
            chunk = os.read(master, 65536)
            assert chunk, screen
            pending += decoder.decode(chunk)
            end = 0
            while (token := tokens.match(pending, end)) is not None:
                end = token.end()
                value = token[0]
                if position := re.fullmatch(r'\x1b\[(\d*);?(\d*)H', value):
                    row, col = (int(part or '1') for part in position.groups())
                elif value == '\x1b[2J':
                    cells.clear()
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
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 28, 145, 0, 0))
        process = subprocess.Popen([executable, '--tui'], cwd=root, env=env,
                                   stdin=slave, stdout=slave, stderr=slave)
        wait_for('Ready')
        os.write(master, b'first prompt\r')
        wait_for('MockStarted')
        os.write(master, b'\x18')
        wait_for('Cancelled')
        os.write(master, b'next prompt\r')
        wait_for('MockComplete', 'Ready')
        os.write(master, b'\x03\x03')
        assert process.wait(timeout=8) == 0
    finally:
        if process is not None and process.poll() is None:
            process.kill()
            process.wait()
        os.close(slave)
        os.close(master)


if __name__ == '__main__':
    executable = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/agent-desk').resolve()
    for case in ('permission', 'cancel', 'disconnect'):
        with tempfile.TemporaryDirectory(prefix='agent-desk-backend-') as directory:
            root = Path(directory)
            mock = root / 'fx'
            mock.write_text(f'#!{sys.executable}\n' + MOCK_FX)
            mock.chmod(0o700)
            # 本物の fx へのフォールバックを防ぐ。
            env = {**os.environ, 'PATH': directory, 'XDG_STATE_HOME': str(root / 'state'),
                   'TERM': 'xterm-256color', 'TERM_PROGRAM': 'test', 'REX_BLOCK': '', 'MOCK_CASE': case}
            if case == 'cancel':
                test_cancel(executable, root, env)
            else:
                test_cli(executable, root, env, case)
            print(f'{case}: OK')
