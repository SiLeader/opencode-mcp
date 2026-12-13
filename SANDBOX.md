# 外部管理の隔離アダプター

`local-agent-mcp --config <path>` は [config.example.toml](config.example.toml) の形式を読み込む。設定ファイルはサービス利用者が所有し、権限を `0600` にする。データディレクトリは同じ利用者が所有し、権限を `0700` にする。OpenCode の認証情報は `credential_env` に指定した環境変数から渡す。OpenCode 2.5.0 と管理者の隔離アダプターが利用可能なときにサービスが起動する。

## Docker アダプターの導入

[Docker supervisor](deployment/docker_sandbox.py) は推論コンテナ、タスク専用 OpenCode コンテナ、独立した検証コンテナを管理する。Docker API にアクセスするプロセスはホスト側で動く。タスクコンテナに Docker socket、ホストの認証情報、元ソースツリー、他のタスクをマウントしない。

1. Docker daemon を利用できる専用の非 root ホスト利用者を用意する。OpenCode 2.5.0 の Linux バイナリ、ツール呼び出し対応 GGUF、[Docker 設定例](deployment/docker-sandbox.example.json)のイメージを事前に配置する。実行時のイメージ取得は無効。
2. Docker 設定例から JSON を作り、ファイルと gateway 認証ファイルを `0600`、`state_dir` と MCP の `data_dir` を `0700` にする。`worktree_root` には MCP の `data_dir/worktrees` を作成して指定する。`git_common_dirs` には各プロジェクトの `git rev-parse --path-format=absolute --git-common-dir` の出力を登録する。Docker と共有できる実パスを使う。
3. 32〜128 文字の英数字・`_`・`-` で構成された認証値を生成し、gateway 認証ファイルと、MCP の `opencode.credential_env` が指す環境変数に同じ値を設定する。Docker コンテナ内の OpenCode には別の認証値を割り当てる。
4. ホストの監督サービスで `python3 /usr/local/libexec/docker_sandbox.py serve /etc/local-agent-mcp/docker.json` を起動する。以下のランチャーを `isolation.adapter` に指定する。MCP の `opencode.base_url` を設定したループバックポートに合わせ、モデルの `provider_id` に `delegation-local`、`model_id` に Docker JSON の `model_id` を指定する。agent は `delegated-worker` を使う。

```sh
#!/bin/sh
exec /usr/bin/python3 /usr/local/libexec/docker_sandbox.py client \
    /var/lib/local-agent-sandbox/control.sock "$@"
```

ワーカーはタスクに割り当てた worktree とタスク固有の OpenCode セッション領域だけに書き込める。Git 共通領域は読み取り専用。推論コンテナは、外部ネットワークを持たないワーカーの名前空間に参加し、ループバックで推論を提供する。ワーカーの割当前に固定モデルが利用可能になったことを確認する。`agent_steps` は一つの入力で実行するモデルの段数を制限し、最終ステップのテキスト応答までを含む。ホストの HTTP gateway は認証済みの固定 API だけを対象コンテナへ転送する。検証はネットワークなしの別コンテナで実行し、読み取り専用のソースを専用 tmpfs にコピーしてビルドする。検証コンテナの `CARGO_HOME` は空の tmpfs なので、検証イメージの Cargo キャッシュは使われない。外部クレートに依存するプロジェクトでは、依存を vendor してリポジトリの `.cargo/config.toml` で参照するか、vendor した依存とそれを参照する `/.cargo/config.toml` を検証イメージに含める。

付属アダプターの推論は CPU で動き、コンテキスト 8192 トークン、1 応答の出力 512 トークンに固定している。モデルは試行ごとに起動し、12 秒以内に利用可能にならなければ試行は失敗する。大きなモデルではこれらの値を [docker_sandbox.py](deployment/docker_sandbox.py) で調整する。

Docker CLI は管理者が管理するローカル Unix socket を使う。`state_dir` を他の supervisor と共用しない。Supervisor は終了時に自分のコンテナを停止・削除する。再起動時も同じラベルの残存コンテナを停止してから受付する。タスク固有のセッション状態は `state_dir/sessions` に保持され、次の試行で再マウントする。

並列実行には、Docker JSON と MCP の `server.max_concurrent_tasks` の両方で枠数を設定する。MCP は要求した枠数がアダプターの申告を超えると起動時に拒否する。Docker は枠ごとに OpenCode、独立した推論プロセス、作業領域を割り当てる。モデルファイルは各枠から読み取り専用で参照する。CPU・メモリの設定はコンテナ単位で適用されるため、同時に使う枠数に応じて容量を確保する。

MCP だけが再起動し、元の Docker supervisor と割当が稼働中なら、同じコンテナ、作業領域、OpenCode セッション、配信済みの入力 ID を照合して監視を再開できる。Supervisor の再起動などで照合条件が失われた試行は、停止確認を行って `interrupted` として扱う。

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests/docker -v
sh tests/docker/run-e2e.sh /absolute/path/to/opencode-linux /absolute/path/to/model.gguf
```

## アダプターの契約

`isolation.adapter` に絶対パスで実行ファイルを指定する。実行ファイルは root または MCP サービス利用者が所有し、グループとその他の利用者から書き込み不可にする。MCP は下記のサブコマンドを引数配列で渡し、stdin に単一 JSON 値を書き込む。アダプターは成功時に stdout へ単一 JSON 値を返す。環境は最小の PATH だけを受け取る。MCP が渡すワークスペースと設定された OpenCode の対応を管理者が保証する。

| サブコマンド | stdin | 成功時の stdout |
|---|---|---|
| `probe` | `null` | `{"protocol":1}`。オプションの `max_concurrent_tasks` と `resume` は省略時にそれぞれ `1` と `false` を使用する |
| `assign` | `task_id`、`worktree`、`git_common`、`mode` | 対応する ID とパス、下記の attestation。セッションは割り当てた worktree と同じ絶対パスを参照する |
| `resume` | `assign` と同じ | 元のプロセスと同一の作業領域がまだ有効な場合に同じ attestation を返す。`probe` で `resume:true` を返したアダプターにだけ呼び出す |
| `verify` | `task_id`、`program`、`args`、`timeout_secs` | `status`、`exit_code`、`duration_ms`、任意の `stdout_excerpt`、`stderr_excerpt` |
| `quiesce` | `task_id`、`allow_verification` | `{"quiescent":true}`。対象の書き込みと実行が停止または隔離された場合だけ返す。true は停止後に同じタスクの独立検証を許可する |

`assign` の応答例を以下に示す。

```json
{
  "task_id": "3ed2b1e4-428b-4b18-8441-98f509f61bfe",
  "worktree": "/var/lib/local-agent-mcp/worktrees/3ed2b1e4-428b-4b18-8441-98f509f61bfe",
  "git_common": "/workspace/backend/.git",
  "worktree_read_only": false,
  "git_common_read_only": true,
  "workspace_only": true,
  "network_local_only": true,
  "worker_credentials_isolated": true,
  "project_config_disabled": true
}
```

- `worktree_read_only` は `read_only` のとき true、`edit` のとき false。ワーカーは対象 worktree のみを書き込み可能とし、`read_only` は OS のマウント制約で保護する。Git 共通領域、他のタスク、元ツリー、DB、成果物をワーカーから書き込み可能にしない。
- OpenCode には固定したローカル推論先のみを許可する。管理ポリシーで外部 provider、外部 MCP、plugin、skill、websearch と不要なツールを無効化し、プロジェクトから設定を上書きできないようにする。
- `verify` はワーカーから分離した実行環境で、設定済みの検証コマンドを引数配列で実行する。環境にはワーカーやサービスの認証情報を渡さない。ソース領域は読み取り専用とし、必要ならコンパイルを専用の一時領域で行う。結果は `passed`、`failed`、`timed_out`、`skipped`、`error` のいずれか。出力抜粋はマスキングして各 4 KiB 以内にする。
- `quiesce` は再試行可能とし、未割当のタスクでも実行が存在しなければ成功を返す。アダプターのクライアントプロセスが終了した場合も、ワーカーと検証プロセスを別途停止できる仕組みを用意する。同じタスクの再割当時には既存セッションと worktree を再利用する。
- 複数枠を申告するアダプターは対象タスクごとに隔離、HTTP 転送、停止、検証を扱う。`resume` は既存の実行状態を照会する操作で、コンテナの作成、再起動、プロンプト再送を伴わない。
