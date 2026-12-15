import json
import os
import select
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


def call(*args, cwd=None, env=None, input=None):
    return subprocess.run(args, cwd=cwd, env=env, input=input, text=True, capture_output=True)


class FcomTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.repo = Path(self.tmp.name) / 'repo'
        self.repo.mkdir()
        self.bin = Path(self.tmp.name) / 'bin'
        self.bin.mkdir()
        fx = self.bin / 'fx'
        fx.write_text('#!/usr/bin/env python3\nimport json,os,sys,time\np=sys.stdin.read()\nassert "Diff" in p\ntime.sleep(float(os.environ.get("FX_DELAY", "0")))\nif os.environ.get("FX_FAIL"):\n sys.exit(1)\nmessages=json.loads(os.environ.get("FX_MESSAGES", "[\\"feat: first\\",\\"docs: second\\"]"))\nprint(json.dumps({"final_output":json.dumps({"commits":[{"message":messages[0],"changes":[1]},{"message":messages[1],"changes":[2]}]})}))\n')
        fx.chmod(0o755)
        self.env = dict(os.environ, PATH=f'{self.bin}:{os.environ["PATH"]}',
                        GIT_AUTHOR_NAME='Tester', GIT_AUTHOR_EMAIL='test@example.org',
                        GIT_COMMITTER_NAME='Tester', GIT_COMMITTER_EMAIL='test@example.org')
        self.git('init', '-q')
        (self.repo / 'one.txt').write_text('old\n')
        self.git('add', 'one.txt')
        self.git('commit', '-qm', 'initial')

    def git(self, *args):
        result = call('git', *args, cwd=self.repo, env=self.env)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def start_json_plan(self):
        (self.repo / 'one.txt').write_text('new\n')
        (self.repo / 'two.txt').write_text('untracked\n')
        child = subprocess.Popen([str(ROOT / 'fcom'), '--json-stdio'], cwd=self.repo,
                                 env=self.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 stderr=subprocess.PIPE, text=True)

        def cleanup():
            if child.poll() is None:
                child.kill()
            child.communicate()

        self.addCleanup(cleanup)
        self.assertTrue(select.select([child.stdout], [], [], 10)[0], 'timed out waiting for plan')
        plan = json.loads(child.stdout.readline())
        self.assertEqual(plan['event'], 'plan')
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')
        self.assertEqual(plan['commits'][0], {
            'message': 'feat: first',
            'files': [{'path': 'one.txt', 'binary': False, 'added': 1, 'removed': 1}],
        })
        return child, plan

    def test_json_plan_commits_only_after_matching_approval(self):
        child, plan = self.start_json_plan()
        stdout, stderr = child.communicate(json.dumps({'action': 'approve', 'plan_id': plan['plan_id']}) + '\n', timeout=10)
        self.assertEqual(child.returncode, 0, stderr)
        self.assertEqual(json.loads(stdout), {'event': 'result', 'status': 'committed'})
        self.assertEqual(self.git('log', '-2', '--format=%s').splitlines(), ['docs: second', 'feat: first'])

    def test_json_cancel_eof_and_invalid_approval_do_not_commit(self):
        for payload, event in [('{"action":"cancel"}\n', 'result'), ('', 'result'),
                               ('{"action":"approve","plan_id":"wrong"}\n', 'error'),
                               ('not JSON\n', 'error')]:
            with self.subTest(payload=payload):
                child, _ = self.start_json_plan()
                stdout, stderr = child.communicate(payload, timeout=10)
                self.assertEqual(child.returncode, int(event == 'error'), stderr)
                data = json.loads(stdout)
                self.assertEqual(data['event'], event)
                if event == 'result':
                    self.assertEqual(data['status'], 'cancelled')
                self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')

    def test_json_approval_rechecks_changed_worktree(self):
        child, plan = self.start_json_plan()
        (self.repo / 'one.txt').write_text('changed after review\n')
        stdout, stderr = child.communicate(json.dumps({'action': 'approve', 'plan_id': plan['plan_id']}) + '\n', timeout=10)
        self.assertEqual(child.returncode, 1, stderr)
        self.assertEqual(json.loads(stdout)['event'], 'error')
        self.assertIn('changed during confirmation', stderr)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')

    def test_json_no_changes_does_not_generate_a_plan(self):
        fx = self.bin / 'fx'
        fx.unlink()
        result = call(str(ROOT / 'fcom'), '--json-stdio', cwd=self.repo, env=self.env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), {'event': 'result', 'status': 'no_changes'})
        self.assertEqual(result.stderr, '')

    def test_split_including_staged_and_untracked(self):
        (self.repo / 'one.txt').write_text('new\n')
        self.git('add', 'one.txt')
        (self.repo / 'two.txt').write_text('untracked\n')
        result = call(str(ROOT / 'fcom'), cwd=self.repo, env=self.env, input='y\n')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git('log', '-2', '--format=%s').splitlines(), ['docs: second', 'feat: first'])
        self.assertEqual(self.git('status', '--porcelain'), '')
        self.assertIn('one.txt (+1/-1 lines)', result.stdout)
        self.assertIn('two.txt (+1/-0 lines)', result.stdout)
        self.assertIn('Generating commit plan...', result.stderr)
        self.assertNotIn('diff --git', result.stdout)
        self.assertNotIn('untracked', result.stdout)

    def test_reject_keeps_staged_data(self):
        (self.repo / 'one.txt').write_text('new\n')
        self.git('add', 'one.txt')
        (self.repo / 'two.txt').write_text('untracked\n')
        before = self.git('status', '--porcelain')
        result = call(str(ROOT / 'fcom'), cwd=self.repo, env=self.env, input='n\n')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git('status', '--porcelain'), before)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')

    def test_one_prompt_message_edit(self):
        (self.repo / 'one.txt').write_text('new\n')
        (self.repo / 'two.txt').write_text('untracked\n')
        result = call(str(ROOT / 'fcom'), cwd=self.repo, env=self.env,
                      input='{"1":"fix: custom","2":"chore: other"}\n')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git('log', '-2', '--format=%s').splitlines(), ['chore: other', 'fix: custom'])
        self.assertEqual(result.stdout.count('Commit these changes?'), 1)

    def test_separate_hunks_in_one_file(self):
        (self.repo / 'one.txt').write_text(''.join(f'line {i}\n' for i in range(30)))
        self.git('add', 'one.txt')
        self.git('commit', '-qm', 'long file')
        lines = (self.repo / 'one.txt').read_text().splitlines(keepends=True)
        lines[1] = 'first change\n'
        lines[25] = 'second change\n'
        (self.repo / 'one.txt').write_text(''.join(lines))
        result = call(str(ROOT / 'fcom'), cwd=self.repo, env=self.env, input='y\n')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git('log', '-2', '--format=%s').splitlines(), ['docs: second', 'feat: first'])
        self.assertEqual(self.git('status', '--porcelain'), '')
        self.assertEqual(result.stdout.count('one.txt (+1/-1 lines)'), 2)

    def test_invalid_fx_message_cannot_be_committed(self):
        (self.repo / 'one.txt').write_text('new\n')
        (self.repo / 'two.txt').write_text('untracked\n')
        env = dict(self.env, FX_MESSAGES='["first", "docs: second"]')
        result = call(str(ROOT / 'fcom'), cwd=self.repo, env=env, input='y\n')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')

    def test_invalid_edited_message_aborts(self):
        (self.repo / 'one.txt').write_text('new\n')
        (self.repo / 'two.txt').write_text('untracked\n')
        result = call(str(ROOT / 'fcom'), cwd=self.repo, env=self.env,
                      input='{"1":"untyped message"}\n')
        self.assertEqual(result.returncode, 0)
        self.assertIn('Cancelled.', result.stdout)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')

    def test_fx_failure_clears_progress_without_committing(self):
        (self.repo / 'one.txt').write_text('new\n')
        env = dict(self.env, FX_FAIL='1', FX_DELAY='0.1')
        result = call(str(ROOT / 'fcom'), cwd=self.repo, env=env, input='y\n')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Generating commit plan...', result.stderr)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')

    def test_reverted_staged_change_is_not_silently_dropped(self):
        (self.repo / 'one.txt').write_text('new\n')
        self.git('add', 'one.txt')
        (self.repo / 'one.txt').write_text('old\n')
        result = call(str(ROOT / 'fcom'), cwd=self.repo, env=self.env, input='y\n')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('staged', result.stderr)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')

    def test_tree_all_commits_dirty_worktrees_and_skips_clean(self):
        other = Path(self.tmp.name) / 'other worktree\nwith spaces'
        clean = Path(self.tmp.name) / 'clean'
        self.git('worktree', 'add', '-qb', 'other', str(other))
        self.git('worktree', 'add', '-qb', 'clean', str(clean))
        for root in (self.repo, other):
            (root / 'one.txt').write_text('new\n')
            (root / 'two.txt').write_text('untracked\n')
        self.git('add', 'one.txt')
        subdir = other / 'subdir'
        subdir.mkdir()
        result = call(str(ROOT / 'fcom'), '--tree', 'all', cwd=subdir,
                      env=self.env, input='y\n')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.count('Worktree:'), 2)
        self.assertEqual(result.stdout.count('Commit these changes?'), 1)
        self.assertLess(result.stdout.index('4. docs: second'), result.stdout.index('Commit these changes?'))
        for root in (self.repo, other):
            status = call('git', 'status', '--porcelain', cwd=root, env=self.env)
            self.assertEqual(status.returncode, 0, status.stderr)
            self.assertEqual(status.stdout, '')
            log = call('git', 'log', '-2', '--format=%s', cwd=root, env=self.env)
            self.assertEqual(log.stdout.splitlines(), ['docs: second', 'feat: first'])
        self.assertEqual(self.git('log', 'clean', '-1', '--format=%s'), 'initial')

    def test_tree_all_without_changes_does_not_call_fx(self):
        env = dict(self.env, FX_FAIL='1')
        result = call(str(ROOT / 'fcom'), '--tree', 'all', cwd=self.repo, env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), 'No changes to commit.')
        self.assertNotIn('Generating commit plan...', result.stderr)

    def test_tree_all_cancellation_keeps_all_worktrees_unchanged(self):
        other = Path(self.tmp.name) / 'other'
        self.git('worktree', 'add', '-qb', 'other', str(other))
        for root in (self.repo, other):
            (root / 'one.txt').write_text('new\n')
            (root / 'two.txt').write_text('untracked\n')
        before = self.git('status', '--porcelain')
        result = call(str(ROOT / 'fcom'), '--tree', 'all', cwd=self.repo,
                      env=self.env, input='n\n')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.count('Worktree:'), 2)
        self.assertEqual(result.stdout.count('Commit these changes?'), 1)
        self.assertEqual(self.git('status', '--porcelain'), before)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')
        self.assertEqual(self.git('log', 'other', '-1', '--format=%s'), 'initial')
        status = call('git', 'status', '--porcelain', cwd=other, env=self.env)
        self.assertEqual(status.stdout.strip(), before)

    def test_tree_all_stops_on_failure(self):
        other = Path(self.tmp.name) / 'other'
        self.git('worktree', 'add', '-qb', 'other', str(other))
        for root in (self.repo, other):
            (root / 'one.txt').write_text('new\n')
            (root / 'two.txt').write_text('untracked\n')
        env = dict(self.env, FX_FAIL='1')
        result = call(str(ROOT / 'fcom'), '--tree', 'all', cwd=self.repo,
                      env=env, input='y\ny\n')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout.count('Worktree:'), 1)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')
        self.assertEqual(self.git('log', 'other', '-1', '--format=%s'), 'initial')

    def test_tree_all_edits_use_global_commit_numbers(self):
        other = Path(self.tmp.name) / 'other'
        self.git('worktree', 'add', '-qb', 'other', str(other))
        for root in (self.repo, other):
            (root / 'one.txt').write_text('new\n')
            (root / 'two.txt').write_text('untracked\n')
        result = call(str(ROOT / 'fcom'), '--tree', 'all', cwd=self.repo,
                      env=self.env, input='{"1":"fix: main","3":"fix: other"}\n')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.count('Commit these changes?'), 1)
        self.assertEqual(self.git('log', '-2', '--format=%s').splitlines(),
                         ['docs: second', 'fix: main'])
        self.assertEqual(self.git('log', 'other', '-2', '--format=%s').splitlines(),
                         ['docs: second', 'fix: other'])

    def test_tree_all_later_plan_failure_makes_no_commits(self):
        other = Path(self.tmp.name) / 'other'
        self.git('worktree', 'add', '-qb', 'other', str(other))
        for root in (self.repo, other):
            (root / 'one.txt').write_text('new\n')
            (root / 'two.txt').write_text('untracked\n')
        fx = self.bin / 'fx'
        fx.write_text(fx.read_text().replace('if os.environ.get("FX_FAIL"):',
                                            'if os.getcwd().endswith("/other"):'))
        result = call(str(ROOT / 'fcom'), '--tree', 'all', cwd=self.repo,
                      env=self.env, input='y\n')
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout.count('Worktree:'), 2)
        self.assertNotIn('Commit these changes?', result.stdout)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')
        self.assertEqual(self.git('log', 'other', '-1', '--format=%s'), 'initial')

    def test_tree_all_rechecks_earlier_worktree_before_committing(self):
        other = Path(self.tmp.name) / 'other'
        self.git('worktree', 'add', '-qb', 'other', str(other))
        for root in (self.repo, other):
            (root / 'one.txt').write_text('new\n')
            (root / 'two.txt').write_text('untracked\n')
        fx = self.bin / 'fx'
        fx.write_text(fx.read_text().replace('p=sys.stdin.read()',
            'p=sys.stdin.read()\nif os.getcwd().endswith("/other"):\n'
            f' open({str(self.repo / "one.txt")!r}, "w").write("concurrent change\\n")'))
        result = call(str(ROOT / 'fcom'), '--tree', 'all', cwd=self.repo,
                      env=self.env, input='y\n')
        self.assertEqual(result.returncode, 1)
        self.assertIn('repository changed', result.stderr)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')
        self.assertEqual(self.git('log', 'other', '-1', '--format=%s'), 'initial')

    def test_invalid_tree_option(self):
        result = call(str(ROOT / 'fcom'), '--tree', 'other', cwd=self.repo, env=self.env)
        self.assertEqual(result.returncode, 1)
        self.assertIn('Usage: fcom [--tree all]', result.stderr)

    def test_staged_setting(self):
        (self.repo / 'one.txt').write_text('new\n')
        self.git('add', 'one.txt')
        (self.repo / 'two.txt').write_text('untracked\n')
        self.assertEqual(call(str(ROOT / 'fcom-config'), 'staged', cwd=self.repo, env=self.env).returncode, 0)
        # fx returns an invalid plan for one unit, so nothing can be committed.
        result = call(str(ROOT / 'fcom'), cwd=self.repo, env=self.env, input='y\n')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.git('log', '-1', '--format=%s'), 'initial')
        self.assertIn('two.txt', self.git('status', '--porcelain'))


if __name__ == '__main__':
    unittest.main()
