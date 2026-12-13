# local-agent-mcp

Codex や Claude Code をメインエージェントとし、実装を [OpenCode](https://opencode.ai/) に委譲する MCP サーバー。メインエージェントは設計、レビュー、統合を担当する。OpenCode はタスクごとの Git worktree で実装とテストを行い、元の作業ツリーは変更しない。

| モード | 用途 | 必要なもの |
|---|---|---|
| 軽量 (`mode = "none"`) | 手元の OpenCode とモデル設定をそのまま使う | OpenCode V2（2.4.5 で確認）、Git |
| 隔離 (`mode = "managed_sandbox"`) | ローカル LLM に限定し、Docker などで隔離する | [SANDBOX.md](SANDBOX.md) を参照 |

> [!WARNING]
> 軽量モードに OS レベルの隔離はない。OpenCode と検証コマンドは現在のユーザー権限で動き、shell を使える。worktree の外への書き込みや外部通信は防げないため、信頼できるリポジトリとモデルで使う。

## 軽量モードの導入

1. ビルドしてインストールする。

   ```sh
   cargo install --locked --path .
   ```

2. [config.lightweight.example.toml](config.lightweight.example.toml) を `~/.config/local-agent-mcp/config.toml` などにコピーし、モデルとプロジェクトを書き換える。`root` は Git リポジトリの最上位を絶対パスで指定する。

3. クライアントに登録する。

   Claude Code:

   ```sh
   claude mcp add --scope user local-agent -- local-agent-mcp --config "$HOME/.config/local-agent-mcp/config.toml"
   ```

   Codex (`~/.codex/config.toml`):

   ```toml
   [mcp_servers.local_agent]
   command = "/home/you/.cargo/bin/local-agent-mcp"
   args = ["--config", "/home/you/.config/local-agent-mcp/config.toml"]
   startup_timeout_sec = 40
   tool_timeout_sec = 120
   ```

   Codex は一部の環境変数だけを MCP サーバーに渡す。provider の API キーを環境変数で設定している場合は、その名前を `env_vars = ["..."]` に追加する。

`opencode serve` は MCP サーバーが自動で起動し、終了時に停止する。

## 使い方

メインエージェントに「この実装を local-agent に委譲して」と依頼する。手順は MCP の instructions としてエージェントに渡る。

1. `local_delegate_task` で委譲し、`local_get_task_status` で完了を待つ。
2. `local_get_task_result` と `local_get_task_diff` でレビューする。失敗した検証の出力は結果に含まれる。
3. 修正は `local_revise_task` で依頼する。失敗した検証の出力は OpenCode にも渡る。
4. 問題がなければ、結果の `patch_path` を `git apply` で適用する。
5. `local_finalize_task` で判断を記録し、`local_cleanup_task` で worktree を削除する。

## 軽量モードの動作

- 作業は `base_commit`（既定は HEAD）から始まる。未コミットの変更は OpenCode から見えず、委譲時に `warning` を返す。
- `allowed_files` を省略するとリポジトリ全体を変更できる。指定した場合、範囲外の変更は結果から除外し、`removed_out_of_scope` に記録する。検証は除外後の内容に対して行う。
- `.gitignore` とユーザーのグローバル ignore に一致するファイルは差分に含めない。バイナリファイルの変更には対応しない。
- 検証コマンドは worktree で実行する。`node_modules` など Git 管理外の依存は、worktree には最初から存在しない。
- 失敗、キャンセル、タイムアウト時も、それまでの変更をパッチとして保存する。保存できなかった変更ごと削除する場合は、`local_cleanup_task` に `discard: true` を指定する。
- クライアントを終了すると実行中のタスクは `interrupted` になる。途中までのパッチは残るが、再開はできない。
- クライアントのセッションごとにサーバーが起動し、`~/.local/state/local-agent-mcp/instance-N` の空いている番号を使う。タスクは番号ごとに分かれ、他のセッションからは見えない。
- 起動や実行に失敗したときは、上記ディレクトリの `opencode.log` を確認する。

## 開発

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

設計は [SPEC.md](SPEC.md)、検証の記録は [IMPLEMENTATION_PLAN.md](IMPLEMENTATION_PLAN.md) を参照。
