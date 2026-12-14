import codecs
import fcntl
import json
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
import json, os, sys
from pathlib import Path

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

for line in sys.stdin:
    req = json.loads(line)
    method = req['method']
    if method == 'session/load':
        sid = req['params']['sessionId']
        assert sid in ('parent', 'child')
        for message_id, text in [('source', 'source text'), ('tail', 'tail text')]:
            emit(method='session/update', params=dict(sessionId=sid, update=dict(
                sessionUpdate='agent_message_chunk', messageId=message_id, content=dict(type='text', text=text))))
    if method == 'session/prompt':
        with open('prompts', 'a') as log:
            log.write(json.dumps(req['params']) + '\n')
    result = {
        'initialize': {'protocolVersion': 1, 'agentCapabilities': {'loadSession': True, 'sessionCapabilities': {'list': {}}}},
        'session/new': {'sessionId': 'initial'},
        'session/list': {'sessions': [{'sessionId': 'parent', 'cwd': os.getcwd(), 'title': 'Parent'}]},
        'session/load': {},
        'session/prompt': {'stopReason': 'end_turn'},
    }[method]
    emit(id=req['id'], result=result)
'''


def test_fork_draft(executable):
    with tempfile.TemporaryDirectory(prefix='agent-desk-fork-') as directory:
        root = Path(directory)
        mock = root / 'fx'
        mock.write_text(f'#!{sys.executable}\n' + MOCK_FX)
        mock.chmod(0o700)
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 28, 145, 0, 0))
        # PATH を偽の fx のみにして、失敗時も本物のモデルに接続しない。
        try:
            process = subprocess.Popen([str(executable), '--tui'], cwd=root,
                stdin=slave, stdout=slave, stderr=slave,
                env={**os.environ, 'PATH': directory, 'XDG_STATE_HOME': str(root / 'state'), 'TERM': 'xterm-256color'})
        finally:
            os.close(slave)
        decoder = codecs.getincrementaldecoder('utf-8')()
        token_pattern = re.compile(r'\x1b\[[0-?]*[ -/]*[@-~]|\x1b(?!\[).|[^\x1b]')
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
                    elif value == '\x1b[2J':
                        cells.clear()
                    elif value in ('\x1b[?25l', '\x1b[?25h'):
                        cursor_visible = value.endswith('h')
                    elif len(value) == 1 and value.isprintable():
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
            escape()
            send(b's')
            wait_for(lambda screen: 'Parent' in screen)
            send(b'j\r')
            wait_for(lambda screen: 'tail text' in screen and cursor_visible)
            escape()
            send(b'k\r')
            wait_for(lambda screen: 'source text' in screen and 'tail text' not in screen)
            send(b'vlllllf')
            wait_for(lambda screen: '❯ > source' in screen)
            prompts = root / 'prompts'
            assert not prompts.exists(), '分岐を開いただけで session/prompt が送信された'
            send(b'\r')
            wait_for(lambda _: prompts.exists() and prompts.stat().st_size > 0)
            [sent] = [json.loads(line) for line in prompts.read_text().splitlines()]
            assert sent['sessionId'] == 'child'
            assert sent['prompt'][0]['text'].strip() == '> source'
            send(b'\x03\x03')
            assert process.wait(timeout=3) == 0
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            os.close(master)


if __name__ == '__main__':
    test_fork_draft(Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/agent-desk').resolve())
    print('分岐時は下書きのみ、Enter 後に分岐先へ1回送信: OK')
