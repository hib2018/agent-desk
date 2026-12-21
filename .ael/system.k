import ael
import ael.impl
import ael.ref

ael.Component("terminal_ui") {
    title = "端末 UI"
    statement = "キー操作を解釈し、会話、選択範囲、下書きを表示する。"
    uses = [
        ael.Use(ref.component("agent_backend")) { purpose = "セッションの読み込みと明示的な送信を依頼する。" },
        ael.Use(ref.component("agent_management")) { purpose = "独立したエージェントの状態と確認待ちを表示し、利用者の選択を渡す。" }
    ]
    preserves = [ref.invariant("fork_requires_explicit_send")]
}

ael.Component("agent_backend") {
    title = "エージェント接続と引き継ぎ"
    statement = "接続先ごとに会話と権限を区別し、工程ごとの担当と選択された情報から引き継ぎ下書きを作る。"
    uses = [ael.Use(ref.component("fx_connection")) { purpose = "既定の接続先として fx の ACP 通信を使う。" }]
    preserves = [ref.invariant("handoff_requires_confirmation")]
}

ael.Invariant("handoff_requires_confirmation") {
    title = "引き継ぎ時の明示的な送信確認"
    category = "safety"
    statement = "接続先の変更だけでは送信しない。送信前に提案の版と判定を照合し、全項目の承認なしに実装依頼を作らない。"
    scope = [ref.component("agent_backend"), ref.component("terminal_ui")]
}

impl.Bind(ref.invariant("handoff_requires_confirmation")) {
    verified_by = [impl.file("tests/providers_pty.py")]
}

impl.Bind(ref.component("agent_backend")) {
    owns = [impl.glob("src/backend.rs"), impl.glob("src/chat.rs"), impl.glob("src/session.rs"), impl.glob("src/pi.rs"), impl.glob("src/sakana.rs"), impl.glob("src/codex.rs"), impl.glob("src/workflow.rs")]
}

ael.Component("fx_connection") {
    title = "fx 接続"
    statement = "fx の子プロセスと通信し、セッションを読み込む。"
}

ael.Component("desktop_ui") {
    title = "GPUI チャットとワークスペース"
    statement = "macOS の --gui は外部送信しない。--gui --fx では共通の chat で復元・分岐と明示送信を行い、下書きを分離する。管理中は親を固定し、Desk の自動起動を抑止して fx だけを操作する。計画登録・提案判定・実行承認・開始を分離し、権限要求ごとの明示選択だけを返す。Git・Note・Skills・AEL の取得は非同期。worktree は作成先確認後のみ作成し、判定保存やスキル挿入では送信しない。"
}
impl.Bind(ref.component("desktop_ui")) { owns = [impl.glob("src/gui.rs"), impl.glob("src/gui/*.rs")] }

ael.Component("cli") {
    title = "CLI 起動と共通データ"
    statement = "起動オプションを解釈し、実行する画面または CLI を選ぶ。"
}

ael.Component("workspace_tools") {
    title = "ワークスペース操作と表示の補助"
    statement = "ローカルファイル、エディター、表示、Git 連携を補助する。"
}

ael.Component("commit_with_fx") {
    title = "コミット計画 CLI"
    statement = "fx でコミット計画を作り、承認された計画を Git に適用する。"
}

impl.Bind(ref.component("commit_with_fx")) {
    code = [impl.file("tools/commit-with-fx/fcom"), impl.file("tools/commit-with-fx/fcom-config")]
}

ael.Component("prop_review_cli") {
    title = "提案レビュー CLI"
    statement = "提案の生成、提案のレビュー、レビュー履歴の検証を扱う。"
}

impl.Bind(ref.component("prop_review_cli")) { owns = [impl.glob("tools/prop-review/**")] }

ael.Invariant("fork_requires_explicit_send") {
    title = "会話の分岐では送信しない"
    category = "safety"
    statement = "分岐先を開いても、ユーザーが送信するまで session/prompt は発行しない。"
    scope = [ref.component("terminal_ui")]
}

ael.Operation(ref.component("terminal_ui"), "open_fork") {
    title = "会話を分岐する"
    statement = "現在の会話を複製し、選択中の発言を親チャットへの戻り先として記録する。"
    pre = ["応答中ではなく、発言を選択しており、下書き・添付・未保存コメントがない。"]
    post = ["空の入力欄で分岐先を開き、引用やコメントは送信しない。Rex 内では親タブを残して別タブを開く。"]
    preserves = [ref.invariant("fork_requires_explicit_send")]
}

impl.Bind(ref.component("terminal_ui")) { owns = [impl.glob("src/tui.rs"), impl.glob("src/tui/agents.rs"), impl.glob("src/tui/review.rs"), impl.glob("src/tui/sticky.rs")] }
impl.Bind(ref.component("fx_connection")) { owns = [impl.glob("src/fx.rs")] }
impl.Bind(ref.component("cli")) { owns = [impl.glob("src/main.rs")] }
impl.Bind(ref.component("workspace_tools")) {
    owns = [impl.glob("src/ael.rs"), impl.glob("src/agent_diff.rs"), impl.glob("src/attachment.rs"), impl.glob("src/fcom.rs"), impl.glob("src/leaf.rs"), impl.glob("src/markdown.rs"), impl.glob("src/prop_review.rs"), impl.glob("src/rex_edit.rs"), impl.glob("src/workspace.rs")]
}
impl.Bind(ref.component("terminal_ui").operation("open_fork")) {
    code = [impl.symbol("screen_loop", file = "src/tui.rs")]
}
impl.Bind(ref.invariant("fork_requires_explicit_send")) {
    verified_by = [impl.file("tests/fork_draft_pty.py")]
}

ael.Component("agent_management") {
    title = "並列エージェントとタスク管理"
    statement = "Desk が UI に依存せずエージェントとタスクの状態監視・復元・保存を行う。Provider とは独立した ID で会話、操作ログ、セッション、作業場所、担当と履歴を管理する。"
    uses = [ael.Use(ref.component("agent_backend")) { purpose = "専用ワーカーから既存のアダプターを呼ぶ。" }]
    preserves = [ref.invariant("agent_isolation"), ref.invariant("task_execution_gate")]
}
impl.Bind(ref.component("agent_management")) {
    owns = [impl.glob("src/agents.rs"), impl.glob("src/worker.rs"), impl.glob("src/tasks.rs"), impl.glob("src/tasks/team.rs"), impl.glob("src/tasks/team/auto.rs"), impl.glob("src/worktrees.rs")]
}
ael.Invariant("agent_isolation") {
    title = "作業場所と権限要求の分離"
    category = "safety"
    statement = "作業場所は子プロセスごとに指定し、書き込み可能なターンの同一ツリーでの競合を拒否する。権限は現在のワーカーの該当ターンにのみ返し、操作とエラーの履歴を他の担当に混ぜない。"
    scope = [ref.component("agent_management"), ref.component("agent_backend")]
}
ael.Invariant("task_execution_gate") {
    title = "割り当てと送信の分離"
    category = "safety"
    statement = "割り当てや復元だけでは実行せず、実装タスクは担当・作業場所・セッションと全件承認済みの提案を送信前に再照合する。再接続時もレビュー待ちの担当に次の作業を送らない。親が提案した新規担当とタスクは全件検証し、確認後のみ一括登録する。既存担当は上書きせず、登録、一括起動、実行を分離する。登録後に生成する実装提案は未承認とし、内容の一致を確かめて提案承認・実装承認・送信を別操作にする。通常予約は Pi・Sakana の非実装に限定する。Auto 自律実行は別途承認された計画の fx 各担当の次の一回に限定し、実装は同一作業場所の独立検証成功まで完了させない。失敗・承認範囲変更・再起動で後続を自動送信しない。単独対応や集約結果は元の親への下書きに留める。"
    scope = [ref.component("agent_management"), ref.component("terminal_ui")]
}
impl.Bind(ref.invariant("agent_isolation")) { verified_by = [impl.file("tests/agents_pty.py")] }
impl.Bind(ref.invariant("task_execution_gate")) { verified_by = [impl.file("tests/agents_pty.py")] }
