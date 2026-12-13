# 検証の記録と比較ベンチマーク

## 実機確認

2026-12-13 に Linux x64 版 OpenCode 2.4.5 と、決められたツール呼び出しを返す模擬 LLM サーバーで確認した。実モデルの品質は対象外。

- モデル一覧はロケーションごとに非同期で読み込まれ、最初の応答は空になる。読み込みを最大 10 秒待つ。
- 編集、shell、同一セッションでの修正、パッチの適用、60 段の履歴の照合、2 プロセスの並行実行が成功した。
- `allowed_files` 外への編集ツールと worktree 外への編集ツールは拒否された。shell による worktree 外への書き込みは成功した（OS レベルの隔離がないことによる既知の制約）。`read_only` では編集と shell のツールが提供されなかった。
- shell 実行中と推論中のキャンセル、タイムアウト、MCP の強制終了の後に、shell の子プロセスと OpenCode は残らなかった。

## 委譲比較ベンチマーク

[比較ランナー](tests/benchmark/compare.py)はメインエージェント単独の構成と委譲構成をペアで実行する。固定コミット、指示、受け入れ条件、検証コマンドを共有する。各試行では新規チェックアウトを用意し、提出されたパッチを別のチェックアウトへ適用して検証する。成果物は試行ごとのパッチと `report.json`。経過時間、修正回数、取得できたトークン数、検証成功率を集計する。

以下の形式で試験計画を用意する。 `direct` と `delegated` には、測定環境で構成したメインエージェント単独と MCP 付きの構成 を呼び出すコマンドを指定する。ドライバーは一時チェックアウトをカレントディレクトリとして起動され、標準入力で `base_commit`、`instruction`、`acceptance_criteria` の JSON を受け取る。最終成果を作業ツリーに書き出して、標準出力に任意の整数項目 `revisions`、`gpt_input_tokens`、`gpt_output_tokens`、`local_input_tokens`、`local_output_tokens` を含む JSON オブジェクトを返す。取得できない項目は省略する。検証コマンドの終了コードで受け入れ条件を判定する。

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
