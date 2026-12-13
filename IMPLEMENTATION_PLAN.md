# OpenCode Delegation MCP Server 実装計画

## Phase 0 の検証記録

対象は OpenCode **2.5.0**。macOS arm64 版はインストール済みの Desktop 2.5.0 に付属する CLI を使い、Linux arm64 版は npm の固定リリースの配布 SHA-512 を照合した。専用サーバーを一時領域で起動し、実機の `GET /openapi.json` のレスポンスを [schemas/opencode-v2.json](schemas/opencode-v2.json) に保存した。SHA-256 は `1e93db43324081a710f435ff83c34a356eb79d375f201a79179331c3b97ab5b3`。OpenAPI の `info.version` は `0.0.1` なのでサーバーのリリース判定には `GET /api/info` を使う。 [固定版の npm パッケージ](https://registry.npmjs.org/@opencode/cli/2.5.0) · [公開 API リファレンス](https://opencode.ai/docs/build/api)

| 検証項目 | 結果・設計への反映 |
|---|---|
| 認証・互換性 | 認証なしで `401`、固定版は Basic 認証で `200`。macOS と Linux で取得したスキーマが一致 |
| ロケーション | `GET /api/location` の `location[directory]`、セッション作成時の `location.directory` と応答の一致を確認 |
| セッション・プロンプト | 作成・取得・削除と指定 ID による再投入の重複排除を確認。旧 `POST .../message` は `404`。作成時にモデルと agent、`POST .../prompt` にテキストと投入 ID を設定 |
| 待機・中断 | アイドル時と未配信の inbox 項目が残る場合の wait は `204`。実モデルの稼働中の interrupt は `true`、wait 後の outcome は `interrupted`、停止後の再 interrupt は `false`。通常のメッセージ一覧の `idle` に依存せず、配信 ID、セッションの終了時刻と `outcome` を照合する |
| 権限 | `ask` により発生した要求を取得し、`decision: "reject"` で解決できることを確認 |
| ローカル推論 | 外部ネットワークなしの llama.cpp で Qwen 3.5 2B Q4_K_M を実行。モデルによる `read` 呼び出しと、fixture にだけ置いた値の回答を確認。OpenCode が応答に `variant: "default"` を追加する場合がある |
| OS 隔離 | 非 root、読み取り専用のコンテナ root、外部ネットワークなし。Git 共通領域への書き込み・外部 IP への接続は拒否され、worktree への書き込みは成功。元ツリーは不変。fixture のプロジェクト設定とプラグインの効果も生じなかった |
| 独立検証 | 別コンテナで読み取り専用の fixture を使い、作業領域への書き込みを拒否。実行可能な専用 tmpfs で `cargo test --offline` が成功し、OpenCode の認証変数が渡らないことを確認 |

2026-12-12 の実行で固定スキーマの単体テスト 3 件と API 結合テスト 5 件が成功した。Kev-4B ではテキスト生成非対応のため失敗したので、[Qwen 3.5 2B Q4_K_M の固定コミット](https://huggingface.co/bartowski/Qwen_Qwen3.5-2B-GGUF/tree/7d26695454df6de5fbcce2e58681e62dae06ce43)に切り替えた。配布 SHA-256 は `57a1085840f497d764a7fc5d346922dbde961efb54cc792ea81d694fd846a1d8`。

### 検証の再実行

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests/phase0 -v
sh tests/phase0/run-container.sh /absolute/path/to/opencode-linux /absolute/path/to/model.gguf
```

1 行目は固定スキーマの単体テスト。2 行目は Docker、Linux arm64 版 OpenCode 2.5.0、チャットとツール呼び出しに対応する GGUF、`rust:1.100-trixie`、スクリプトに固定した llama.cpp のイメージを使用する。GGUF は Docker と共有されているパスを指定する。ホストで作った一時 Git リポジトリだけを使う。OpenCode コンテナ内で API テストを実行し、推論は同じネットワーク名前空間のループバック経由とする。スクリプトは専用コンテナと fixture を終了時に削除する。

## Phase 1

Phase 0 のリリース互換性、実モデルからのツール呼び出し、隔離環境での worktree と独立検証が確認できた時点で着手する。各段階で単体・結合テストを追加し、最後に実 OpenCode を使う opt-in E2E を行う。

| 順序 | 責務・実装箇所 | 検証 |
|---|---|---|
| 1 | `config`、`error`、`mcp`。Rust 2024、公式 `rmcp` の stdio と `schemars` の DTO。CLI は `--config` を受け付ける。設定・データディレクトリの所有者と権限、URL、設定 ID、再帰防止を起動時に確認。stderr にログを出す | stdio 初期化と tools/list、未知フィールド、設定権限、再帰環境、プロトコル出力を検証 |
| 2 | `domain`、`persistence`。状態遷移表、UUID、revision。公式 SQLx マイグレーションで SQLite WAL、外部キー、状態履歴を作る。データディレクトリの単一プロセスロックを確保。受付・revision・冪等キーを同じトランザクションで更新 | 同時受付、同時修正、再送の一致・衝突、状態遷移、排他起動、既存 DB 再オープン |
| 3 | `opencode`。固定版 DTO と `reqwest` を使い、起動時の互換性検証、制限付き HTTP、許可モデル確認、ID を利用した投入照合を実装。権限・フォーム、状態の照合、停止を扱う | 固定スキーマ契約および wiremock による通信切断、応答喪失、認証失敗、古い idle、権限拒否、停止未確認 |
| 4 | `workspace`、`artifact`。管理下の Git 作業領域、固定ベースライン、パスと全変更の検査、独立プロセス隔離、パッチと検証結果の不変保存。Git のメタデータはホスト側で pin し、ワーカーが管理するパスから再解決しない | 実 Git で staged・untracked・ignored・削除・リネーム・リンクを網羅。検証の変更検出、バイナリ・上限超過、カーソルの成果物・フィルター照合と UTF-8 境界 |
| 5 | `application`。DB ベースの単一ワーカー、タイムアウトとキャンセル、保守的な復旧、取得と修正の公開ツールを接続。プロンプト構築とモデル報告の上限はアプリケーション境界で管理 | delegate/status/result/diff/revise/cancel の stdio E2E。検証失敗、再起動、取消と完了の競合、過去の attempt の不変性 |

### Phase 1 の実行境界

- 起動時に OS の隔離と OpenCode 専用設定を確認し、条件を満たさない実行を拒否する。検証 fixture の `docker exec` はネットワークを公開せずに検証するための経路。実装では、管理者が構成した専用サービスへのアクセスと、各タスクに割り当てられるファイルシステム・ネットワークを照合する。ワーカーから本 MCP、Docker socket、MCP の制御用認証情報へ到達できないことを確認する。
- 固定セッション ID と attempt の投入 ID を副作用前に永続化する。受付後は inbox、配信済みメッセージ、当該入力の後の assistant・終端を照合する。停止確認が取れない場合は `interrupted` を記録して作業領域を保全する。
- Git コマンドは引数配列、NUL 区切りの出力と exit status を使う。作業ツリー側の Git ポインター・設定・フック・フィルターによってホストで任意処理が実行されないように隔離する。Git 共通ディレクトリを読み取り専用にできない構成では、仕様のとおり独立 clone を評価する。
- 検証ランナーには管理者定義の実行ファイル・引数・環境だけを渡す。プロセスグループまたは隔離環境単位で停止し、変更範囲と差分は検証前後で照合する。

Phase 1 の完了時に以下を実行する。sandbox 内の Cargo コマンドは `RUSTC_WRAPPER` を空にする。

```sh
RUSTC_WRAPPER= cargo fmt --all -- --check
RUSTC_WRAPPER= cargo clippy --locked --all-targets -- -D warnings
RUSTC_WRAPPER= cargo test --locked
```

## Phase 2

Phase 1 の E2E を維持した上で、プロジェクト・モデル・タスク一覧とレビュー確定・クリーンアップ、保存期間と監査、複数枠スケジューラ、安全に相関できる復旧の順に追加する。既存 DB の移行、安定カーソル、領域の削除確定と成果物の保全、再起動と同時実行を結合テストする。同一条件の委譲比較は実モデルによる opt-in とする。Phase 3 は仕様上の任意拡張。

## 現在の実装と検証範囲

Phase 1 の委譲ライフサイクルに加え、Phase 2 の一覧、レビュー確定、明示クリーンアップ、複数枠、成果物の保存期限処理、再起動時の照合を実装した。状態遷移、レビュー、取消理由、停止確認、期限処理は SQLite に記録する。範囲違反があれば、停止確認後に違反内容を隔離して直前の安全なスナップショットへ復元する。復元を確認できた試行は `needs_revision`、確認できなければ `failed` とする。失敗・取消・タイムアウト時は途中の変更を成果物として保存する。保存済み成果物が確認できない worktree のクリーンアップは、`discard` の指定がなければ拒否する。

Rust の stdio 結合テストでは、模擬 OpenCode と実 Git を使い、受付、検証失敗からの修正、同一セッションの再利用、過去の差分取得、確定、確認付きクリーンアップを検証する。運用用 Docker アダプターの起動と設定は [SANDBOX.md](SANDBOX.md) を参照する。

### 実モデル E2E

OpenCode 2.5.0 と Qwen 3.5 2B Q4_K_M を利用し、[Rust MCP の stdio 経由の試験](tests/docker_e2e.rs)を実行した。

- 2026-12-12 に 2 タスクを並行実行し、OpenCode API で両方の入力の配信を確認した時点で MCP プロセスを強制終了した。再起動後は両タスクの監視を再開し、OpenCode のユーザーメッセージが試行ごとに一件であることを確認した。
- 初回の委譲で worktree の `answer()` が `41` になった。別コンテナの `cargo test --locked --offline` が失敗し、タスクは `needs_revision` となった。
- 修正依頼で `42` になり、検証は成功して `ready_for_review` になった。OpenCode の DB にあるセッションが一つで、両試行の送信 ID がそのセッションのメッセージに一致することを確認した。
- ベースラインからの初回差分と、`41` から `42` への修正差分を取得できた。元リポジトリの試験ファイルは同一内容だった。
- 検証プロセスからソースマウントへの書き込み、OpenCode へのループバック接続、Docker socket と OpenCode 認証変数へのアクセスができないことを試験した。

### 軽量モードの実機確認

2026-12-13 に Linux x64 版 OpenCode 2.4.5 と、決められたツール呼び出しを返す模擬 LLM サーバーで確認した。実モデルの品質は対象外。

- モデル一覧はロケーションごとに非同期で読み込まれ、最初の応答は空になる。読み込みを最大 10 秒待つ。
- 編集、shell、同一セッションでの修正、パッチの適用、60 段の履歴の照合、2 プロセスの並行実行が成功した。
- `allowed_files` 外への編集ツールと worktree 外への編集ツールは拒否された。shell による worktree 外への書き込みは成功した（隔離しないモードの既知の制約）。`read_only` では編集と shell のツールが提供されなかった。
- shell 実行中と推論中のキャンセル、タイムアウト、MCP の強制終了の後に、shell の子プロセスと OpenCode は残らなかった。

## 委譲比較ベンチマーク

[比較ランナー](tests/benchmark/compare.py)は通常 Codex と委譲構成をペアで実行する。固定コミット、指示、受け入れ条件、検証コマンドを共有する。各試行では新規チェックアウトを用意し、提出されたパッチを別のチェックアウトへ適用して検証する。成果物は試行ごとのパッチと `report.json`。経過時間、修正回数、取得できたトークン数、検証成功率を集計する。

以下の形式で試験計画を用意する。 `direct` と `delegated` には、測定環境で構成した通常 Codex および MCP 付き Codex を呼び出すコマンドを指定する。ドライバーは一時チェックアウトをカレントディレクトリとして起動され、標準入力で `base_commit`、`instruction`、`acceptance_criteria` の JSON を受け取る。最終成果を作業ツリーに書き出して、標準出力に任意の整数項目 `revisions`、`gpt_input_tokens`、`gpt_output_tokens`、`local_input_tokens`、`local_output_tokens` を含む JSON オブジェクトを返す。取得できない項目は省略する。検証コマンドの終了コードで受け入れ条件を判定する。

```json
{
  "project": "/absolute/path/to/project",
  "base_commit": "0123456789012345678901234567890123456789",
  "instruction": "小規模な実装を追加する",
  "acceptance_criteria": ["指定した振る舞いを追加し、回帰テストに合格する"],
  "direct": ["/absolute/path/to/direct-codex-driver"],
  "delegated": ["/absolute/path/to/delegated-codex-driver"],
  "verify": ["/absolute/path/to/check-acceptance"],
  "repetitions": 3,
  "timeout_secs": 900
}
```

```sh
python3 tests/benchmark/compare.py plan.json benchmark-output
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests/benchmark -v
```

人手レビューでは各パッチを同じ基準で 1〜5 点で評価する。`{"001-direct.patch": 4, "001-delegated.patch": 5}` のように保存し、`python3 tests/benchmark/compare.py benchmark-output/report.json scored-report.json --score scores.json` で集計へ追加できる。実モデルを含む比較試験は測定環境のドライバーと利用枠を用意したときに実行する。
