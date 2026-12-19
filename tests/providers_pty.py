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


SESSION = 'shared-id'
MOCK = r'''
import json
import os
from pathlib import Path
import sys


provider = Path(sys.argv[0]).name
args = sys.argv[1:]
session = 'shared-id'
handoff = os.environ['MOCK_HANDOFF'] == '1'


def emit(**frame):
    print(json.dumps(frame), flush=True)


def record(file, value):
    with Path(file).open('a') as log:
        log.write(value + '\n')


if provider == 'fx':
    if args == ['usage', '--json']:
        emit()
        sys.exit()
    assert args == ['acp', '--auto'], args
    def update(role, text, index=0):
        emit(jsonrpc='2.0', method='session/update', params=dict(sessionId=session, update=dict(
            sessionUpdate=f'{role}_message_chunk', messageId=f'{role}-{index}', content=dict(type='text', text=text))))

    sessions = {}
    for line in sys.stdin:
        req = json.loads(line)
        method = req['method']
        params = req['params']
        if method == 'session/new' and handoff:
            session = f'fx-{len(sessions) + 1}'
            sessions[session] = []
        if method == 'session/load':
            session = params['sessionId']
            record('fx-load', session)
            if handoff:
                for index, text in enumerate(sessions[session]):
                    update('user', text, index)
                    update('agent', 'FxReply', index)
            else:
                assert session == 'shared-id', req
                update('agent', 'FxHistory SharedQuote')
        if method == 'session/prompt':
            assert params['sessionId'] == session, req
            text = params['prompt'][0]['text']
            if handoff:
                if text.startswith('計画:'):
                    revised = Path('prop-review-tmp/review.456')
                    revised.mkdir()
                    (revised / 'proposal.txt').write_text('RevisedItem\nApproval/Comment:\n\n')
                    (revised / 'title.txt').write_text('RevisedPlan')
                sessions[session].append(text)
                record('handoff-prompts', json.dumps([provider, session, text]))
            else:
                if os.environ['MOCK_PI_FAIL'] == '1':
                    record('fx-blocks', json.dumps(params['prompt']))
                record('fx-prompts', text)
            update('agent', 'FxReply')
        result = {
            'initialize': {'protocolVersion': 1, 'agentCapabilities': {'loadSession': True,
                'sessionCapabilities': {'list': {}}}},
            'session/new': {'sessionId': session},
            'session/list': {'sessions': [{'sessionId': session, 'cwd': os.getcwd(), 'title': 'FxSession'}]},
            'session/load': {},
            'session/prompt': {'stopReason': 'end_turn'},
        }[method]
        emit(jsonrpc='2.0', id=req['id'], result=result)
else:
    assert provider == 'pi' and args[args.index('--mode') + 1] == 'rpc', args
    assert all(flag in args for flag in ('--no-tools', '--no-extensions', '--no-mcp', '--no-approve')), args
    directory = Path(args[args.index('--session-dir') + 1])
    resume = '--session' in args
    if handoff:
        if resume:
            session_file = Path(args[args.index('--session') + 1])
            session = json.loads(session_file.read_text().splitlines()[0])['id']
        else:
            # fx と同じ ID・ターン番号でも判定と確認結果を分離する。
            session = f'fx-{len(list(directory.glob("*.jsonl"))) + 1}'
            session_file = directory / f'{session}.jsonl'
    else:
        session_file = directory / 'fixture.jsonl'
        if resume:
            assert Path(args[args.index('--session') + 1]) == session_file, args
    record('pi-start', 'resume' if resume else 'new')
    if not resume:
        session_file.write_text(json.dumps(dict(type='session', id=session, cwd=os.getcwd())) + '\n')
    for line in sys.stdin:
        req = json.loads(line)
        kind = req['type']
        failure = os.environ['MOCK_PI_FAIL'] == '1'
        if kind == 'get_state':
            data = dict(sessionId=session, sessionFile=str(session_file))
        elif kind == 'get_messages':
            assert resume, req
            record('pi-load', session)
            if handoff:
                data = dict(messages=[json.loads(line) for line in session_file.read_text().splitlines()[1:]])
            else:
                data = dict(messages=[dict(role='assistant', content=[dict(type='text', text='PiHistory SharedQuote')])])
        else:
            assert kind == 'prompt' and not failure, req
            if handoff:
                record('pi-attempts', json.dumps(req['message']))
                if Path('reject-next').exists():
                    Path('reject-next').unlink()
                    emit(type='response', id=req['id'], command=kind, success=False)
                    continue
                record('handoff-prompts', json.dumps([provider, session, req['message']]))
                Path('fixture-changes').write_text('MockPiChange\n')
                for role, text in [('user', req['message']), ('assistant', 'PiReply')]:
                    record(session_file, json.dumps(dict(role=role, content=[dict(type='text', text=text)])))
            else:
                record('pi-prompts', req['message'])
            data = {}
        emit(type='response', id=req['id'], command=kind, success=not failure, data=data)
        if kind == 'prompt':
            emit(type='message_update', assistantMessageEvent=dict(type='text_delta', delta='PiReply'))
            if not handoff:
                import time
                for _ in range(800):
                    if Path('finish-pi').exists():
                        break
                    time.sleep(0.01)
                else:
                    raise TimeoutError('Pi response not released')
            emit(type='agent_settled', aborted=False)
'''


def test_providers(executable, fail=False, handoff=False, fx_only=False):
    with tempfile.TemporaryDirectory(prefix='agent-desk-providers-') as directory:
        root = Path(directory)
        for name in (('fx',) if fx_only else ('fx', 'pi')):
            mock = root / name
            mock.write_text(f'#!{sys.executable}\n' + MOCK)
            mock.chmod(0o700)
        if handoff:
            git = Path(shutil.which('git')).resolve()
            subprocess.run([git, 'init', '-q'], cwd=root, check=True)
            (root / 'git').symlink_to(git)
            (root / '.git/info/exclude').write_text('/state/\n/fx\n/pi\n/git\n/handoff-prompts\n/pi-attempts\n/reject-next\n/pi-start\n/fx-load\n/pi-load\n/prop-review-tmp/\n')
            folder = root / 'prop-review-tmp/review.123'
            folder.mkdir(parents=True)
            (folder / 'proposal.txt').write_text('PrivateProposalItem\nApproval/Comment:\n\n')
            (folder / 'request.txt').write_text('PrivateOriginalRequest\n')
            (root / '.agent-desk-note.md').write_text('PrivateWorkspaceNote\n')
        # 実際の fx や Pi が見つからない PATH に限定する。
        env = {**os.environ, 'PATH': directory, 'XDG_STATE_HOME': str(root / 'state'),
               'TERM': 'xterm-256color', 'TERM_PROGRAM': 'test', 'REX_BLOCK': '',
               'MOCK_PI_FAIL': str(int(fail)), 'MOCK_HANDOFF': str(int(handoff))}
        master, slave = pty.openpty()
        process = None
        decoder = codecs.getincrementaldecoder('utf-8')()
        tokens = re.compile(r'\x1b\][^\x1b\x07]*(?:\x1b\\|\x07)|\x1b\[[0-?]*[ -/]*[@-~]|\x1b(?![\[\]]).|[^\x1b]')
        pending, row, col, cells = '', 1, 1, {}
        cursor_visible = False

        def wait_for(*texts, cursor=None, absent=''):
            nonlocal pending, row, col, cursor_visible
            deadline = time.monotonic() + 8
            # shortcut: ratatui の差分描画だけを復元し、別の端末制御が必要になったら見直す。
            while True:
                screen = '\n'.join(''.join(cells.get((y, x), ' ') for x in range(1, 77)) for y in range(1, 29))
                flat = ''.join(screen.split())
                if all(''.join(text.split()) in flat for text in texts) and (cursor is None or cursor == cursor_visible) and (not absent or ''.join(absent.split()) not in flat):
                    return screen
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

        def send(keys):
            os.write(master, keys)

        def sessions(*texts):
            send(b'\x1b')
            wait_for(cursor=False)
            send(b's')
            return wait_for('Enter 開く', *texts)

        def no_prompts():
            assert not (root / 'fx-prompts').exists()
            assert not (root / 'pi-prompts').exists()

        def launch():
            return subprocess.Popen([executable, '--tui'], cwd=root, env=env,
                                    stdin=slave, stdout=slave, stderr=slave)

        def stop():
            send(b'\x03\x03')
            # 最後の再描画で擬似端末の出力が詰まると終了キーを処理できない。
            deadline = time.monotonic() + 7
            while process.poll() is None and time.monotonic() < deadline:
                if select.select([master], [], [], 0.1)[0]:
                    os.read(master, 65536)
            assert process.wait(timeout=1) == 0

        def comments(ours, theirs):
            send(b'\x1b')
            wait_for(cursor=False)
            send(b'p')
            screen = wait_for('コメント 1件', ours)
            assert theirs not in screen, screen
            send(b'i')
            wait_for('Ready', cursor=True)

        def test_handoff():
            log = root / 'handoff-prompts'

            def prompts():
                return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

            send(b'\x1b')
            wait_for(cursor=False)
            send(b'r\r')
            wait_for('PrivateProposalItem')
            send(b'as\r')
            wait_for('保存済み', 'H 引き継ぎ')
            if fx_only:
                for number, stage in enumerate(('調査', '計画', '実装', '検証', '実装'), 1):
                    if number == 3:
                        send(b'H')
                        wait_for('計画の再レビュー', 'RevisedPlan')
                        send(b'\r')
                        wait_for('未確認 1', 'RevisedItem')
                        send(b'as\r')
                        wait_for('保存済み', 'H 引き継ぎ')
                    send(b'H\x12\r')
                    wait_for('送信確認', f'{stage} → fx')
                    assert len(prompts()) == number - 1
                    send(b's')
                    wait_for('提案を紐づけました')
                    send(b'R')
                    wait_for(f'提案の確認 · ターン {number}')
                    assert prompts()[-1][:2] == ['fx', 'fx-1'] and prompts()[-1][2].startswith(stage + ':')
                assert len(prompts()) == 5
                return
            send(b'y\r')
            wait_for('送信確認')
            assert not prompts()
            send(b's')
            wait_for('提案を紐づけました')
            send(b'R')
            wait_for('提案の確認', 'H 引き継ぎ')
            send(b'H')
            wait_for('下書き', '調査 → fx', 'o-依頼 r-提案・判定 d-差分 v-確認')
            for stage in ('計画', '実装', '検証', '調査'):
                send(b'\x0e')
                wait_for(f'{stage} → fx')
            send(b'\t\x0fRetryNote')
            wait_for('調査 → Pi', 'o+依頼 r-提案・判定 d-差分 v-確認')
            send(b'\r')
            wait_for('下書き', '宛先: Pi:fx-1', absent='送信確認')
            assert len(prompts()) == 1, prompts()
            send(b'\r')
            wait_for('送信確認')
            assert len(prompts()) == 1, prompts()
            (root / 'reject-next').touch()
            send(b's')
            wait_for('r で依頼を再確認')
            send(b'r')
            wait_for('下書き', '追記: RetryNote', 'Pi が入力を受け付けませんでした', absent='送信確認')
            attempts = root / 'pi-attempts'
            assert len(attempts.read_text().splitlines()) == 1 and len(prompts()) == 1
            send(b'\r')
            wait_for('送信確認', 'RetryNote')
            send(b's')
            wait_for('提案を紐づけました')
            first, retry = attempts.read_text().splitlines()
            assert first == retry
            send(b'R')
            wait_for('提案の確認 · ターン 1', 'B 元 fx-1 #1')
            _, (provider, session, text) = prompts()
            assert (provider, session) == ('pi', 'fx-1'), prompts()
            assert text.startswith('調査:') and 'PrivateOriginalRequest' in text, text
            assert 'PrivateProposalItem' not in text and 'PrivateWorkspaceNote' not in text, text

            state = root / 'state/agent-desk'
            [fx_turn] = state.glob('workspace-*/fx/fx-1.turn-1.json')
            pi_turn = fx_turn.parent.parent / 'Pi' / fx_turn.name
            assert json.loads(fx_turn.read_text())['session'] == 'fx-1'
            assert json.loads(pi_turn.read_text())['session'] == 'Pi:fx-1'
            send(b'vMockEvidence\r')
            wait_for('動作確認: MockEvidence')
            assert json.loads(pi_turn.read_text())['result'] == 'MockEvidence'
            assert 'result' not in json.loads(fx_turn.read_text())
            send(b'H')
            wait_for('下書き', '計画 → Pi', 'o-依頼 r-提案・判定 d-差分 v-確認')
            send(b'\t\x12\x04\x16')
            wait_for('計画 → fx', 'o-依頼 r+提案・判定 d+差分 v+確認')
            send(b'\r')
            wait_for('下書き', '宛先: fx-2', absent='送信確認')
            assert len(prompts()) == 2, prompts()
            send(b'\r')
            wait_for('送信確認')
            assert len(prompts()) == 2, prompts()
            send(b's')
            wait_for('提案を紐づけました')
            send(b'R')
            wait_for('提案の確認', 'B 元 Pi:fx-1 #1')
            *_, (provider, session, text) = prompts()
            assert len(prompts()) == 3 and (provider, session) == ('fx', 'fx-2'), prompts()
            assert text.startswith('計画:') and '[承認済み] PrivateProposalItem' in text, text
            assert 'MockEvidence' in text and 'MockPiChange' in text, text
            assert 'PrivateOriginalRequest' not in text and 'PrivateWorkspaceNote' not in text, text

            send(b'B')
            wait_for('提案の確認', 'N 先 fx-2 #1', 'MockEvidence')
            send(b'N')
            wait_for('提案の確認', 'B 元 Pi:fx-1 #1')
            assert len(prompts()) == 3, prompts()

            send(b'H')
            wait_for('計画の再レビュー', 'RevisedPlan', absent='送信確認')
            send(b'\rH')
            wait_for('RevisedItem', '未確認 1', absent='下書き')
            assert len(prompts()) == 3
            send(b'as\r')
            wait_for('保存済み', 'H 引き継ぎ')
            send(b'H')
            wait_for('下書き', '実装 → fx', '実装には全項目の承認と判定の選択が必要です')
            send(b'\r')
            wait_for('下書き', '実装には全項目の承認と判定の選択が必要です', absent='送信確認')
            assert len(prompts()) == 3, prompts()
            send(b'\x12\r')
            wait_for('送信確認')
            send(b'\t')
            wait_for('下書き', '実装 → Pi', absent='送信確認')
            (root / 'pi').rename(root / 'pi-offline')
            send(b'\r')
            wait_for('Pi を起動できません', '下書き')
            send(b'\t\r')
            wait_for('送信確認', '実装 → fx', 'RevisedItem')
            assert len(prompts()) == 3, prompts()
            send(b's')
            wait_for('提案を紐づけました')
            send(b'R')
            wait_for('提案の確認 · ターン 2', 'B 元 fx-2 #1', 'RevisedItem')
            assert 'RevisedItem' in prompts()[-1][2] and 'PrivateProposalItem' not in prompts()[-1][2]
            assert prompts()[-1][:2] == ['fx', 'fx-2'] and prompts()[-1][2].startswith('実装:'), prompts()

            send(b'H\r')
            wait_for('送信確認', '検証 → fx')
            send(b's')
            wait_for('提案を紐づけました')
            send(b'R')
            wait_for('提案の確認 · ターン 3')
            assert prompts()[-1][:2] == ['fx', 'fx-2'] and prompts()[-1][2].startswith('検証:'), prompts()

            send(b'H')
            wait_for('下書き', '実装 → fx')
            send(b'KeepHandoffDraft')
            wait_for('追記: KeepHandoffDraft')
            send(b'\x1b')
            wait_for('H 引き継ぎ', '送信を取消')
            assert len(prompts()) == 5, prompts()
            send(b'H')
            wait_for('下書き', '実装 → fx', '追記: KeepHandoffDraft')
            send(b'\x12\r')
            wait_for('送信確認')
            proposal = root / 'prop-review-tmp/review.456/proposal.txt'
            before = proposal.read_text()
            proposal.write_text(before.replace('RevisedItem', 'ChangedProposalItem'))
            send(b's')
            wait_for('下書き', '開いた後に提案が変わりました', absent='送信確認')
            assert len(prompts()) == 5, prompts()
            proposal.write_text(before)
            send(b'\r')
            wait_for('送信確認', 'KeepHandoffDraft')
            send(b's')
            wait_for('提案を紐づけました')
            assert len(prompts()) == 6 and prompts()[-1][2].startswith('実装:')
            assert 'KeepHandoffDraft' in prompts()[-1][2]

        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 28, 76, 0, 0))
            process = launch()
            wait_for('Ready', cursor=True)
            if handoff:
                test_handoff()
                stop()
                return
            if fail:
                (root / 'keep.png').write_bytes(b'\x89PNG\r\n\x1a\nTEST')
                send(b'\x1b[200~keep.png\x1b[201~')
                wait_for('keep.png')
                (root / 'keep.png').unlink()
            send(b'KeepThisDraft')
            wait_for('KeepThisDraft')
            sessions('＋ 新規会話 · fx  Tab 切替', '● FxSession')
            send(b'\t')
            wait_for('› ＋ 新規会話 · Pi  Tab 切替')
            send(b'\r')
            wait_for('入力・コメントを破棄（Enter）')
            assert not (root / 'pi-start').exists()
            no_prompts()
            send(b'\x1b')
            wait_for(absent='新規会話')
            send(b'i')
            wait_for('KeepThisDraft', cursor=True)
            assert not (root / 'pi-start').exists()
            no_prompts()
            sessions('＋ 新規会話 · fx  Tab 切替')
            send(b'\t\r')
            wait_for('入力・コメントを破棄（Enter）')
            send(b'\r')
            if fail:
                wait_for('Pi: Pi の get_state に失敗しました')
                assert (root / 'pi-start').read_text().splitlines() == ['new']
                send(b'\x1b')
                wait_for(absent='新規会話')
                send(b'i')
                wait_for('KeepThisDraft', cursor=True)
                no_prompts()
                send(b'\r')
                wait_for('FxReply', 'Ready')
                assert (root / 'fx-prompts').read_text().splitlines() == ['KeepThisDraft']
                _, image = json.loads((root / 'fx-blocks').read_text())
                assert image['type'] == 'image' and image['data'] == 'iVBORw0KGgpURVNU', image
                assert not (root / 'pi-prompts').exists()
            else:
                screen = wait_for('Ready', cursor=True)
                assert 'KeepThisDraft' not in screen
                assert (root / 'pi-start').read_text().splitlines() == ['new']
                no_prompts()
                send(b'PromptForPi\r')
                wait_for('PiReply')
                send(b'\x1b')
                wait_for(cursor=False)
                send(b'siStillHere')
                wait_for('StillHere', cursor=True, absent='新規会話')
                assert not (root / 'fx-load').exists()
                (root / 'finish-pi').touch()
                wait_for('PiReply', 'Ready', 'StillHere')
                send(b'\x7f' * len('StillHere'))
                wait_for(absent='StillHere')
                screen = sessions('＋ 新規会話 · Pi  Tab 切替', 'Pi · ' + SESSION, 'FxSession')
                assert any('●' in row and f'Pi · {SESSION}' in row for row in screen.splitlines()), screen
                send(b'j\r')
                wait_for('FxHistory', 'Ready', cursor=True)
                assert (root / 'fx-load').read_text().splitlines() == [SESSION]
                sessions('● FxSession', 'Pi · ' + SESSION)
                send(b'jj\r')
                wait_for('PiHistory', 'Ready', cursor=True)
                assert (root / 'pi-start').read_text().splitlines() == ['new', 'resume']
                assert (root / 'pi-load').read_text().splitlines() == [SESSION]
                stop()

                state = root / 'state/agent-desk'
                [pi_marker] = state.glob(f'workspace-*/Pi/{SESSION}.session')
                pi_marker.with_suffix('.json').write_text(json.dumps([[0, 10, 21, 'PiComment', 'SharedQuote']]))
                decoder.reset()
                pending, row, col, cursor_visible = '', 1, 1, False
                cells.clear()
                process = launch()
                wait_for('Ready', cursor=True)
                (state / f'{SESSION}.json').write_text(json.dumps([[0, 10, 21, 'LegacyFxComment', 'SharedQuote']]))
                sessions('● FxSession', 'Pi · ' + SESSION)
                send(b'jj\r')
                wait_for('PiHistory', 'Ready', cursor=True)
                comments('PiComment', 'LegacyFxComment')
                sessions('Pi · ' + SESSION, 'FxSession')
                send(b'j\r')
                wait_for('FxHistory', 'Ready', cursor=True)
                comments('LegacyFxComment', 'PiComment')
                assert (root / 'pi-start').read_text().splitlines() == ['new', 'resume', 'resume']
                assert (root / 'pi-prompts').read_text().splitlines() == ['PromptForPi']
                assert not (root / 'fx-prompts').exists()
            stop()
        finally:
            if process is not None and process.poll() is None:
                process.kill()
                process.wait()
            os.close(slave)
            os.close(master)


if __name__ == '__main__':
    executable = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/agent-desk').resolve()
    test_providers(executable)
    print('provider picker and same-ID session routing: OK')
    test_providers(executable, fail=True)
    print('Pi startup failure keeps draft without sending it: OK')
    test_providers(executable, handoff=True)
    print('explicit fx/Pi handoffs, stage selection, and linked evidence: OK')
    test_providers(executable, handoff=True, fx_only=True)
    print('single-provider review, implementation, verification and rework: OK')
