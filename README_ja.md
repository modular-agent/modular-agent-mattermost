# Mattermost Modules for Modular Agent

Modular Agent 用の Mattermost 連携モジュール。メッセージ送信、履歴取得、チャンネル一覧、WebSocket によるリアルタイムイベント受信を提供します。

[English](README.md) | 日本語

## 機能一覧

- **Post** — Mattermost チャンネルへのテキスト送信、スレッド返信、画像送信
- **History** — チャンネルのメッセージ履歴を取得
- **Channels** — ボットユーザーが所属するチャンネル一覧を取得
- **Listener** — WebSocket でリアルタイムにメッセージを受信（自動再接続付き）
- **ToMessage** — Mattermost メッセージオブジェクトを LLM 用 Message 形式に変換

## セットアップ

### グローバル設定または環境変数

| グローバル設定 | 環境変数 | 説明 |
| -------------- | -------- | ---- |
| `mattermost_token` | `MATTERMOST_TOKEN` | Bot トークンまたはパーソナルアクセストークン |
| `server_url` | `MATTERMOST_URL` | Mattermost サーバーURL（例: `https://mattermost.example.com`） |

### Bot アカウントの作成

1. **システムコンソール > 統合機能 > Bot アカウント** で Bot アカウントが有効になっていることを確認
2. **統合機能 > Bot アカウント > Bot アカウントを追加** から Bot を作成
3. 生成されたアクセストークンをコピー — これが `mattermost_token` になります

または、**プロフィール > セキュリティ > パーソナルアクセストークン** からパーソナルアクセストークンを作成することもできます。

### ID の確認方法

- **チャンネル ID**: チャンネルを開き、チャンネル名のヘッダーをクリックすると表示されるダイアログから ID をコピーできます。または Channels モジュールを使って全チャンネルの ID を一覧取得できます。
- **チーム ID**: API（トークン付きで `GET /api/v4/teams`）または **システムコンソール > チーム**（管理者のみ）から確認できます。

## Feature Flags

| Feature | デフォルト | 説明 |
| ------- | ---------- | ---- |
| `image` | Yes | Post と Listener モジュールの画像アップロード・ダウンロード対応 |

## Mattermost/Post

Mattermost チャンネルにメッセージを送信します。Mattermost は標準 Markdown をネイティブサポートしているため、Markdown はそのまま渡されます。整形後に空になるメッセージとストリーミング途中の部分メッセージは投稿せずスキップします。

### 設定

| 設定 | 型 | デフォルト | 説明 |
| ---- | -- | ---------- | ---- |
| `channel_id` | string | "" | 入力が送信先を指定しないときの Mattermost チャンネル ID |
| `show_tool_calls` | boolean | false | メッセージ内のツール呼び出しを「Tool Call: \<name\>」行として表示 |

### ポート

- **入力**: `message` — String、Message、配列、画像（Value::Image）、または `message`/`channel`/`thread` フィールドを持つオブジェクト

### 画像アップロード

画像（Value::Image）または画像が添付された Message を受信すると、PNG ファイルとしてアップロードし投稿に添付します。`image` feature flag（デフォルトで有効）が必要です。

### チャンネルとスレッド

入力オブジェクトは、Listener の出力と同じキーで送信先を指定します。

- `message` — 投稿する内容。String、Message（画像付きを含む）、または画像
- `channel` — チャンネル ID。無ければ設定の `channel_id`
- `thread` — スレッドの親投稿の ID。指定するとスレッドに返信します

そのため、Listener の値の `message` を応答に差し替えて渡すと、元のチャンネルとスレッドに返ります。組み立てるには、応答と Listener の値の `thread`・`channel` を ZipToObject（`n`: 3、キーは `message`・`thread`・`channel`）でまとめます。

## Mattermost/History

Mattermost チャンネルのメッセージ履歴を新しい順に取得します。

### 設定

| 設定 | 型 | デフォルト | 説明 |
| ---- | -- | ---------- | ---- |
| `channel_id` | string | "" | 履歴を取得する Mattermost チャンネル ID |
| `limit` | integer | 10 | 取得する投稿の最大数 |

### ポート

- **入力**: `trigger` — 任意の値で履歴取得をトリガー
- **出力**: `values` — `text`、`user`、`post_id`、`root_id`、`create_at` フィールドを持つ投稿オブジェクトの配列

> **注意:** 出力ポート名は `values` です。標準メッセージフィールドに加えて Mattermost 固有の `create_at` フィールドを含むためです。

Mattermost の投稿 ID は時系列ソートに使えないため、`create_at`（ミリ秒タイムスタンプ）を出力に含みます。

## Mattermost/Channels

ボットユーザーが所属するチャンネルの一覧を取得します。`team_id` が未設定の場合、ユーザーが所属する最初のチームを自動的に使用します。

### 設定

| 設定 | 型 | デフォルト | 説明 |
| ---- | -- | ---------- | ---- |
| `team_id` | string | "" | Mattermost チーム ID（未設定の場合は自動検出） |
| `limit` | integer | 100 | 返すチャンネルの最大数 |

### ポート

- **入力**: `trigger` — 任意の値でチャンネル一覧取得をトリガー
- **出力**: `channels` — `id`、`name`、`is_private`、`is_archived`、`topic`、`purpose` フィールドを持つチャンネルオブジェクトの配列

## Mattermost/Listener

ソースモジュール（入力なし）。WebSocket 経由で Mattermost のメッセージをリアルタイムに受信します。ワークフロー開始時にリスニングを開始し、メッセージを受信するたびに出力します。切断時は指数バックオフ（1秒〜30秒）で自動再接続します。認証失敗時はリトライを停止します。サーバー URL とトークンが同じ Listener ノードは 1 本の WebSocket 接続を共有し、最後の 1 つが停止すると接続を閉じます。

### 設定

| 設定 | 型 | デフォルト | 説明 |
| ---- | -- | ---------- | ---- |
| `channel_id` | string | "" | チャンネルフィルター（未設定の場合は全チャンネルを受信） |

### ポート

- **出力**: `value` — `message`（Message）、`user`、`channel`、`post_id`、`thread`、`root_id` を含むオブジェクト

`thread` は投稿が属するスレッドを表し、常に入ります。返信では `root_id`、スレッド外の投稿では `post_id` です。

### スレッドごとのインスタンス

スレッドごとに履歴を分けるには、履歴を持つモジュールを、`key` を `thread` にした枠の中に置き、Listener を枠の外からつなぎます。

```
Listener → [ Frame (key: thread): … ] → Post
```

## Mattermost/ToMessage

Mattermost のメッセージオブジェクトを LLM モジュール向けの Value::Message 形式に変換します。

### ポート

- **入力**: `value` — 単一のメッセージオブジェクトまたはメッセージオブジェクトの配列
- **出力**: `message` — Value::Message または Value::Message の配列

## アーキテクチャ

- REST API v4 は `reqwest` で直接実装（サードパーティの Mattermost SDK は不使用）
- リアルタイムイベントは `tokio-tungstenite` による WebSocket 接続
- `MattermostClient` は `(server_url, token)` ペアごとに core のリソースとして共有（Listener の WebSocket 接続も同じ）

## 主要な依存クレート

- [reqwest](https://crates.io/crates/reqwest) — REST API v4 用 HTTP クライアント
- [tokio-tungstenite](https://crates.io/crates/tokio-tungstenite) — リアルタイムイベント用 WebSocket クライアント
- [chrono](https://crates.io/crates/chrono) — 画像ファイル名のタイムスタンプ生成

## ライセンス

Apache-2.0 OR MIT
