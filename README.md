# Mattermost Modules for Modular Agent

Mattermost integration modules for Modular Agent. Post messages, fetch history, list channels, and listen to real-time events via WebSocket.

English | [日本語](README_ja.md)

## Features

- **Post** — Send text messages, threaded replies, and images to Mattermost channels
- **History** — Fetch recent message history from a channel
- **Channels** — List channels the bot user belongs to in a team
- **Listener** — Listen to messages in real-time via WebSocket with auto-reconnect
- **ToMessage** — Convert Mattermost message objects to LLM Message format

## Setup

### Global Config or Environment Variables

| Global Config | Environment Variable | Description |
| ------------- | -------------------- | ----------- |
| `mattermost_token` | `MATTERMOST_TOKEN` | Bot token or personal access token |
| `server_url` | `MATTERMOST_URL` | Mattermost server URL (e.g., `https://mattermost.example.com`) |

### Creating a Bot Account

1. Go to **System Console > Integrations > Bot Accounts** and ensure bot accounts are enabled
2. Go to **Integrations > Bot Accounts > Add Bot Account** to create a bot
3. Copy the generated access token — this is your `mattermost_token`

Alternatively, create a personal access token at **Profile > Security > Personal Access Tokens**.

### Finding IDs

- **Channel ID**: Open the channel, click the channel name header, and copy the ID from the dialog. Or use the Channels module to list all channels with their IDs.
- **Team ID**: Use the API (`GET /api/v4/teams` with your token) or check **System Console > Teams** (admin only).

## Feature Flags

| Feature | Default | Description |
| ------- | ------- | ----------- |
| `image` | Yes | Image upload/download support for Post and Listener modules |

## Mattermost/Post

Posts messages to Mattermost channels. Markdown is passed through as-is since Mattermost supports standard Markdown natively. Messages that are empty after formatting, and partial streaming responses, are skipped without posting.

### Configuration

| Config | Type | Default | Description |
| ------ | ---- | ------- | ----------- |
| `channel_id` | string | "" | The Mattermost channel ID to post to when the input names none |
| `show_tool_calls` | boolean | false | Render tool calls in messages as "Tool Call: \<name\>" lines |

### Ports

- **Input**: `message` — String, Message, array, image (Value::Image), or an object with `message`/`channel`/`thread` fields

### Image Upload

When an image (Value::Image) or a Message with an attached image is received, the image is uploaded as a PNG file and attached to the post. Requires the `image` feature flag (enabled by default).

### Channel and Thread

An input object names where the post goes, with the keys the Listener emits:

- `message` — what to post: String, Message (with an image or not), or image
- `channel` — the channel ID; the `channel_id` config when absent
- `thread` — the ID of the thread's root post, to reply in the thread

A Listener value with `message` replaced by the reply therefore goes back to the channel and thread it came from. To build one, zip the reply with the Listener value's `thread` and `channel` in a ZipToObject (`n`: 3, keys `message`, `thread`, `channel`).

## Mattermost/History

Fetches message history from a Mattermost channel, ordered by most recent first.

### Configuration

| Config | Type | Default | Description |
| ------ | ---- | ------- | ----------- |
| `channel_id` | string | "" | The Mattermost channel ID to fetch history from |
| `limit` | integer | 10 | Maximum number of posts to fetch |

### Ports

- **Input**: `unit` — Any value triggers fetching the history
- **Output**: `values` — Array of post objects with `text`, `user`, `post_id`, `root_id`, `create_at` fields

> **Note:** The output port is named `values` because the output includes Mattermost-specific fields like `create_at` in addition to standard message fields.

The output includes `create_at` (milliseconds timestamp) since Mattermost post IDs are not time-sortable.

## Mattermost/Channels

Lists channels the bot user belongs to. If `team_id` is not configured, automatically uses the first team the user belongs to.

### Configuration

| Config | Type | Default | Description |
| ------ | ---- | ------- | ----------- |
| `team_id` | string | "" | The Mattermost team ID (auto-detected if empty) |
| `limit` | integer | 100 | Maximum number of channels to return |

### Ports

- **Input**: `unit` — Any value triggers fetching the channel list
- **Output**: `channels` — Array of channel objects with `id`, `name`, `is_private`, `is_archived`, `topic`, `purpose` fields

## Mattermost/Listener

Source module (no inputs). Listens to Mattermost messages in real-time via WebSocket. Starts listening when the workflow starts and outputs messages as they arrive. Automatically reconnects with exponential backoff (1s to 30s) on disconnection. Stops retrying on authentication failure. Listener nodes with the same server URL and token share one WebSocket connection, which closes when the last of them stops.

By default the Listener outputs only the posts addressed to the bot: those that mention it and direct messages. A post in a thread the bot was mentioned in is not addressed to it unless it mentions the bot again. Turn on `all` to output every post.

### Configuration

| Config | Type | Default | Description |
| ------ | ---- | ------- | ----------- |
| `channel_id` | string | "" | Optional channel filter. If empty, listens to all channels |
| `all` | boolean | false | Output every post, not only those addressed to the bot |

### Ports

- **Output**: `value` — Object containing `message` (Message), `user`, `channel`, `post_id`, `thread`, `root_id`, `mentioned`, `direct`

`thread` names the thread the post belongs to and is always present: `root_id` for a reply, `post_id` for a post outside a thread.

`mentioned` is true when the post mentions the bot by its username; `@all`, `@channel` and `@here` do not count. `direct` is true for a direct message with the bot.

### One Instance per Thread

To keep a separate history for each thread, put the modules that hold it in a frame with `key` set to `thread`, and connect the Listener to them from outside the frame:

```
Listener → [ Frame (key: thread): … ] → Post
```

## Mattermost/ToMessage

Converts Mattermost message objects into Value::Message format suitable for LLM modules.

### Ports

- **Input**: `value` — Single message object or array of message objects
- **Output**: `message` — Value::Message or array of Value::Message

## Architecture

- REST API v4 via `reqwest` (no third-party Mattermost SDK)
- WebSocket via `tokio-tungstenite` for real-time events
- `MattermostClient` is shared per `(server_url, token)` pair through core's resources, and so is the Listener's WebSocket connection

## Key Dependencies

- [reqwest](https://crates.io/crates/reqwest) — HTTP client for REST API v4
- [tokio-tungstenite](https://crates.io/crates/tokio-tungstenite) — WebSocket client for real-time events
- [chrono](https://crates.io/crates/chrono) — Timestamp formatting for image filenames

## License

Apache-2.0 OR MIT
