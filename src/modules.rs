use std::collections::BTreeMap;
use std::env;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use im::Vector;
use modular_agent_core::photon_rs::PhotonImage;
use modular_agent_core::{
    AsModule, Error, Message, ModularAgent, Module, ModuleContext, ModuleData, ModuleOutput,
    ModuleSpec, Resource, ResourceOptions, Result, Value, async_trait, modular_agent,
};
use tokio::sync::mpsc;
use tracing::error;

use crate::client::{CreatePostRequest, MattermostClient, MattermostPost, WsEvent};

static CATEGORY: &str = "Mattermost";

static PORT_UNIT: &str = "unit";
static PORT_MESSAGE: &str = "message";
static PORT_VALUE: &str = "value";
static PORT_VALUES: &str = "values";
static PORT_CHANNELS: &str = "channels";

static CONFIG_ALL: &str = "all";
static CONFIG_CHANNEL_ID: &str = "channel_id";
static CONFIG_TEAM_ID: &str = "team_id";
static CONFIG_LIMIT: &str = "limit";
static CONFIG_MATTERMOST_TOKEN: &str = "mattermost_token";
static CONFIG_SERVER_URL: &str = "server_url";
static CONFIG_SHOW_TOOL_CALLS: &str = "show_tool_calls";

/// How long the client outlives its last user: a module takes it for one
/// request.
const CLIENT_IDLE: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Config helpers
// ---------------------------------------------------------------------------

fn get_token(ma: &ModularAgent) -> Result<String> {
    if let Some(global_token) = ma
        .get_global_configs(MattermostPostModule::DEF_NAME)
        .and_then(|cfg| cfg.get_string(CONFIG_MATTERMOST_TOKEN).ok())
        .filter(|key| !key.is_empty())
    {
        Ok(global_token)
    } else {
        env::var("MATTERMOST_TOKEN")
            .map_err(|_| Error::InvalidValue("MATTERMOST_TOKEN not set".to_string()))
    }
}

fn get_server_url(ma: &ModularAgent) -> Result<String> {
    if let Some(global_url) = ma
        .get_global_configs(MattermostPostModule::DEF_NAME)
        .and_then(|cfg| cfg.get_string(CONFIG_SERVER_URL).ok())
        .filter(|url| !url.is_empty())
    {
        Ok(global_url)
    } else {
        env::var("MATTERMOST_URL")
            .map_err(|_| Error::InvalidValue("MATTERMOST_URL not set".to_string()))
    }
}

/// The client for the configured server and token, shared by the modules
/// that use them.
async fn build_client(ma: &ModularAgent) -> Result<Resource<MattermostClient>> {
    let token = get_token(ma)?;
    let server_url = get_server_url(ma)?;
    ma.resource_with(
        (server_url.clone(), token.clone()),
        ResourceOptions::new().idle(CLIENT_IDLE),
        || async move { MattermostClient::new(&server_url, &token) },
    )
    .await
}

// ---------------------------------------------------------------------------
// MattermostPostModule
// ---------------------------------------------------------------------------

/// Module for posting messages to Mattermost channels.
///
/// Sends text messages, threaded replies, and images. An object names where the post
/// goes, with the same keys the Listener emits: replace `message` in a Listener value
/// with the reply and the reply goes to the post's channel and thread.
/// Markdown is passed through as-is since Mattermost supports standard Markdown natively.
/// Messages that are empty after formatting, and partial streaming responses,
/// are skipped without posting.
///
/// # Ports
/// - Input `message`: String, Message, array, image, or an object with
///   - `message`: what to post (String, Message, or image)
///   - `channel`: channel ID; the `channel_id` config when absent
///   - `thread`: ID of the thread's root post, to reply in the thread
///
/// # Configuration
/// - `channel_id`: The channel ID to post to when the input names none
/// - `show_tool_calls`: Render tool calls in messages as "Tool Call: <name>" lines
///
/// # Global Configuration
/// - `mattermost_token`: Bot token or personal access token
/// - `server_url`: Mattermost server URL (e.g., "https://mattermost.example.com")
///
/// # Example
/// Given input `"Hello, world!"` with channel_id configured, posts the message
/// to the channel.
#[modular_agent(
    title = "Post",
    category = CATEGORY,
    inputs = [PORT_MESSAGE],
    string_config(name = CONFIG_CHANNEL_ID),
    boolean_config(name = CONFIG_SHOW_TOOL_CALLS, title = "Show Tool Calls", detail),
    string_global_config(name = CONFIG_SERVER_URL, title = "Mattermost Server URL"),
    custom_global_config(name = CONFIG_MATTERMOST_TOKEN, type_ = "password", default = Value::string(""), title = "Mattermost Token"),
)]
struct MattermostPostModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for MattermostPostModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, _ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let config = self.configs()?;
        let outgoing = Outgoing::from_value(&value);
        let channel_id = match outgoing.channel {
            Some(channel) => channel,
            None => config.get_string(CONFIG_CHANNEL_ID)?,
        };
        if channel_id.is_empty() {
            return Err(Error::InvalidValue("Channel ID not configured".to_string()));
        }
        let show_tool_calls = config.get_bool_or_default(CONFIG_SHOW_TOOL_CALLS);

        let Some(body) = outgoing.body else {
            return Ok(());
        };
        // Skip partial streaming responses
        if let Some(msg) = body.as_message()
            && msg.streaming
        {
            return Ok(());
        }

        let client = build_client(self.ma()).await?;

        // Handle image upload
        #[cfg(feature = "image")]
        if let Some(image) = body.as_image() {
            return upload_image_and_post(&client, image, &channel_id, None, outgoing.thread).await;
        }

        // Handle Message with image
        #[cfg(feature = "image")]
        if let Some(msg) = body.as_message()
            && let Some(ref image) = msg.image
        {
            let text = format_message(msg, show_tool_calls);
            let message_text = if text.is_empty() { None } else { Some(text) };
            return upload_image_and_post(
                &client,
                image,
                &channel_id,
                message_text,
                outgoing.thread,
            )
            .await;
        }

        let text = body_text(body, show_tool_calls);
        if text.is_empty() {
            return Ok(());
        }

        let request = CreatePostRequest {
            channel_id,
            message: text,
            root_id: outgoing.thread,
            file_ids: vec![],
        };

        client.create_post(&request).await?;
        Ok(())
    }
}

#[cfg(feature = "image")]
async fn upload_image_and_post(
    client: &MattermostClient,
    image: &PhotonImage,
    channel_id: &str,
    message: Option<String>,
    root_id: Option<String>,
) -> Result<()> {
    let png_bytes = image.get_bytes();
    let filename = format!("image_{}.png", chrono::Utc::now().timestamp_millis());

    let upload_resp = client
        .upload_file(channel_id, &filename, png_bytes, "image/png")
        .await?;

    let file_ids: Vec<String> = upload_resp
        .file_infos
        .iter()
        .map(|f| f.id.clone())
        .collect();

    let request = CreatePostRequest {
        channel_id: channel_id.to_string(),
        message: message.unwrap_or_default(),
        root_id,
        file_ids,
    };

    client.create_post(&request).await?;
    Ok(())
}

fn format_message(msg: &Message, show_tool_calls: bool) -> String {
    let mut parts: Vec<String> = vec![];
    let text = msg.text();
    if !text.is_empty() {
        parts.push(text);
    }
    if show_tool_calls && let Some(tool_calls) = &msg.tool_calls {
        for call in tool_calls {
            parts.push(format!("**Tool Call: {}**", call.function.name));
        }
    }
    parts.join("\n\n")
}

/// What an input value asks Post to post, and where.
struct Outgoing<'a> {
    /// `None` for an object without `message`: nothing to post.
    body: Option<&'a Value>,
    channel: Option<String>,
    thread: Option<String>,
}

impl<'a> Outgoing<'a> {
    fn from_value(value: &'a Value) -> Self {
        let Value::Object(obj) = value else {
            return Self {
                body: Some(value),
                channel: None,
                thread: None,
            };
        };
        let id = |key: &str| {
            obj.get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        Self {
            body: obj.get("message"),
            channel: id("channel"),
            thread: id("thread"),
        }
    }
}

fn body_text(value: &Value, show_tool_calls: bool) -> String {
    match value {
        Value::String(s) => s.to_string(),
        Value::Message(msg) => format_message(msg, show_tool_calls),
        Value::Array(arr) => {
            let texts: Vec<String> = arr
                .iter()
                .filter_map(|v| {
                    v.as_str().map(String::from).or_else(|| {
                        v.as_message()
                            .filter(|m| !m.streaming)
                            .map(|m| format_message(m, show_tool_calls))
                    })
                })
                .filter(|s| !s.is_empty())
                .collect();
            texts.join("\n")
        }
        _ => {
            let json = serde_json::to_string_pretty(&value.to_json()).unwrap_or_default();
            format!("```\n{}\n```", json)
        }
    }
}

// ---------------------------------------------------------------------------
// MattermostHistoryModule
// ---------------------------------------------------------------------------

/// Module for fetching message history from a Mattermost channel.
///
/// Retrieves recent posts from a channel, ordered by most recent first.
///
/// # Ports
/// - Input `unit`: Any value triggers fetching the history
/// - Output `values`: Array of post objects containing `text`, `user`, `post_id`, `root_id`, `create_at`
///
/// # Configuration
/// - `channel_id`: The Mattermost channel ID to fetch history from
/// - `limit`: Maximum number of posts to fetch (default: 10)
#[modular_agent(
    title = "History",
    category = CATEGORY,
    inputs = [PORT_UNIT],
    outputs = [PORT_VALUES],
    string_config(name = CONFIG_CHANNEL_ID),
    integer_config(name = CONFIG_LIMIT),
)]
struct MattermostHistoryModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for MattermostHistoryModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        let config = self.configs()?;
        let channel_id = config.get_string(CONFIG_CHANNEL_ID)?;
        if channel_id.is_empty() {
            return Err(Error::InvalidValue("Channel ID not configured".to_string()));
        }

        let limit = config.get_integer_or_default(CONFIG_LIMIT);
        let limit = if limit <= 0 { 10 } else { limit as u16 };

        let client = build_client(self.ma()).await?;
        let posts = client.get_channel_posts(&channel_id, limit).await?;

        let messages: Vector<Value> = posts.iter().map(post_to_value).collect();

        self.output(ctx, PORT_VALUES, Value::array(messages)).await
    }
}

fn post_to_value(post: &MattermostPost) -> Value {
    let mut obj = im::HashMap::new();

    obj.insert("text".into(), Value::string(post.message.clone()));
    obj.insert("user".into(), Value::string(post.user_id.clone()));
    obj.insert("post_id".into(), Value::string(post.id.clone()));

    if !post.root_id.is_empty() {
        obj.insert("root_id".into(), Value::string(post.root_id.clone()));
    }

    obj.insert("create_at".into(), Value::integer(post.create_at));

    Value::object(obj)
}

// ---------------------------------------------------------------------------
// MattermostChannelsModule
// ---------------------------------------------------------------------------

/// Module for listing Mattermost channels in a team.
///
/// Lists channels the bot user belongs to. If `team_id` is not configured,
/// automatically uses the first team the user belongs to.
///
/// # Ports
/// - Input `unit`: Any value triggers fetching the channel list
/// - Output `channels`: Array of channel objects containing `id`, `name`, `is_private`, `is_archived`, `topic`, `purpose`
///
/// # Configuration
/// - `team_id`: The Mattermost team ID (auto-detected if empty)
/// - `limit`: Maximum number of channels to return (default: 100)
#[modular_agent(
    title = "Channels",
    category = CATEGORY,
    inputs = [PORT_UNIT],
    outputs = [PORT_CHANNELS],
    string_config(name = CONFIG_TEAM_ID),
    integer_config(name = CONFIG_LIMIT),
)]
struct MattermostChannelsModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for MattermostChannelsModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        let config = self.configs()?;
        let limit = config.get_integer_or_default(CONFIG_LIMIT);
        let limit = if limit <= 0 { 100 } else { limit as usize };

        let client = build_client(self.ma()).await?;

        // Resolve team_id: use config or auto-detect from first team
        let team_id = config.get_string_or_default(CONFIG_TEAM_ID);
        let team_id = if team_id.is_empty() {
            let teams = client.get_user_teams().await?;
            teams
                .first()
                .map(|t| t.id.clone())
                .ok_or_else(|| Error::InvalidValue("No teams found for user".to_string()))?
        } else {
            team_id
        };

        let all_channels = client.get_user_channels("me", &team_id).await?;

        let channels: Vector<Value> = all_channels
            .iter()
            .take(limit)
            .map(|ch| {
                let mut obj = im::HashMap::new();
                obj.insert("id".into(), Value::string(ch.id.clone()));
                obj.insert("name".into(), Value::string(ch.name.clone()));
                obj.insert("is_private".into(), Value::boolean(ch.channel_type == "P"));
                obj.insert("is_archived".into(), Value::boolean(ch.delete_at > 0));
                if !ch.header.is_empty() {
                    obj.insert("topic".into(), Value::string(ch.header.clone()));
                }
                if !ch.purpose.is_empty() {
                    obj.insert("purpose".into(), Value::string(ch.purpose.clone()));
                }
                Value::object(obj)
            })
            .collect();

        self.output(ctx, PORT_CHANNELS, Value::array(channels))
            .await
    }
}

// ---------------------------------------------------------------------------
// MattermostListenerModule
// ---------------------------------------------------------------------------

/// Module for listening to Mattermost messages in real-time via WebSocket.
///
/// Connects to the Mattermost WebSocket API and outputs messages as they arrive.
/// Automatically reconnects with exponential backoff on disconnection.
/// By default it outputs only the posts addressed to the bot: those that mention
/// it and direct messages. A post in a thread the bot was mentioned in is not
/// addressed to it unless it mentions the bot again.
///
/// # Ports
/// - Output `value`: Object containing `message` (Message), `user`, `channel`, `post_id`, `thread`, `root_id`,
///   `mentioned`, `direct`.
///   `mentioned` is true when the post mentions the bot by its username; `@all`,
///   `@channel` and `@here` do not count. `direct` is true for a direct message with the bot.
///   `thread` names the thread the post belongs to and is always present: `root_id`
///   for a reply, `post_id` for a post outside a thread. Use it as the `key` of a
///   frame to run each thread as an instance of its own. Post reads `message`,
///   `channel` and `thread` from an object, so the value with `message` replaced by
///   the reply goes back to the same channel and thread
///
/// # Configuration
/// - `channel_id`: Optional channel filter. If empty, listens to all channels.
/// - `all`: Output every post, not only those addressed to the bot
///
/// # Global Configuration
/// - `mattermost_token`: Bot token or personal access token
/// - `server_url`: Mattermost server URL
#[modular_agent(
    title = "Listener",
    category = CATEGORY,
    shared,
    outputs = [PORT_VALUE],
    string_config(name = CONFIG_CHANNEL_ID),
    boolean_config(name = CONFIG_ALL, title = "All Messages"),
)]
struct MattermostListenerModule {
    data: ModuleData,
    subscription: Option<Subscription>,
}

#[async_trait]
impl AsModule for MattermostListenerModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            subscription: None,
        })
    }

    async fn start(&mut self) -> Result<()> {
        let token = get_token(self.ma())?;
        let server_url = get_server_url(self.ma())?;

        let config = self.configs()?;
        let channel_filter = config.get_string_or_default(CONFIG_CHANNEL_ID);
        let channel_filter = if channel_filter.is_empty() {
            None
        } else {
            Some(channel_filter)
        };
        let all = config.get_bool_or_default(CONFIG_ALL);

        let ma = self.ma();
        let subscription = subscribe(
            ma,
            (server_url, token),
            self.id().to_string(),
            Subscriber {
                ma: ma.clone(),
                channel_filter,
                all,
            },
            || async {
                let client = build_client(ma).await?;
                let me = client.get_me().await?;
                let hub = Arc::new(Hub::new(client, me.id, me.username));
                let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
                tokio::spawn(run_connection(hub.clone(), shutdown_rx));
                Ok(HubEntry {
                    hub,
                    _shutdown_tx: shutdown_tx,
                })
            },
        )
        .await?;
        self.subscription = Some(subscription);

        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        self.subscription = None;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Listener connections (keyed by server_url + token)
// ---------------------------------------------------------------------------

struct Subscriber {
    ma: ModularAgent,
    channel_filter: Option<String>,
    all: bool,
}

impl Subscriber {
    fn wants(&self, channel_id: &str, addressed: Addressed) -> bool {
        let in_channel = self
            .channel_filter
            .as_ref()
            .is_none_or(|filter| channel_id == filter);
        in_channel && (self.all || addressed.any())
    }
}

/// Whether a post is addressed to the bot.
#[derive(Clone, Copy, Default)]
struct Addressed {
    mentioned: bool,
    direct: bool,
}

impl Addressed {
    /// `channel_type` is the `posted` event's: `D` for a direct message.
    fn of(post: &MattermostPost, channel_type: Option<&str>, bot_username: &str) -> Self {
        Self {
            mentioned: mentions_username(&post.message, bot_username),
            direct: channel_type == Some("D"),
        }
    }

    fn any(self) -> bool {
        self.mentioned || self.direct
    }
}

/// Whether `text` holds `@username` as a mention of its own: not the start of a
/// longer username, nor the end of an email address. Mattermost ignores trailing
/// dots after a mention, as at the end of a sentence.
fn mentions_username(text: &str, username: &str) -> bool {
    fn is_username_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')
    }
    let text = text.to_lowercase();
    let needle = format!("@{}", username.to_lowercase());
    text.match_indices(&needle).any(|(i, _)| {
        let starts = text[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !is_username_char(c));
        let rest = text[i + needle.len()..].trim_start_matches('.');
        let ends = rest.chars().next().is_none_or(|c| !is_username_char(c));
        starts && ends
    })
}

/// One WebSocket connection and the Listener nodes it feeds, keyed by module id.
struct Hub {
    client: Resource<MattermostClient>,
    bot_user_id: String,
    bot_username: String,
    subscribers: Mutex<BTreeMap<String, Subscriber>>,
    /// Set once the connection task has returned.
    ended: AtomicBool,
}

impl Hub {
    fn new(client: Resource<MattermostClient>, bot_user_id: String, bot_username: String) -> Self {
        Self {
            client,
            bot_user_id,
            bot_username,
            subscribers: Mutex::new(BTreeMap::new()),
            ended: AtomicBool::new(false),
        }
    }
}

/// What core holds for a server and token: the hub and the hold on its
/// connection task.
struct HubEntry {
    hub: Arc<Hub>,
    // Nothing is sent on it: dropping it with the entry ends the connection task.
    _shutdown_tx: mpsc::Sender<()>,
}

/// A Listener node's place on a hub. Dropping it leaves the hub, which closes
/// the connection once no node is left.
struct Subscription {
    entry: Resource<HubEntry>,
    module_id: String,
}

/// Puts a node on the hub held under `key`. `open` is called only when no hub
/// is held under that key yet.
async fn subscribe<F, Fut>(
    ma: &ModularAgent,
    key: (String, String),
    module_id: String,
    subscriber: Subscriber,
    open: F,
) -> Result<Subscription>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<HubEntry>>,
{
    loop {
        let entry = ma.resource(key.clone(), &open).await?;
        // A connection that ended by itself, on an auth failure, is not
        // joined: the node opens one of its own.
        if entry.hub.ended.load(Ordering::Acquire) {
            entry.retire();
            continue;
        }
        entry
            .hub
            .subscribers
            .lock()
            .unwrap()
            .insert(module_id.clone(), subscriber);
        return Ok(Subscription { entry, module_id });
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.entry
            .hub
            .subscribers
            .lock()
            .unwrap()
            .remove(&self.module_id);
    }
}

async fn run_connection(hub: Arc<Hub>, mut shutdown_rx: mpsc::Receiver<()>) {
    listen(&hub, &mut shutdown_rx).await;
    hub.ended.store(true, Ordering::Release);
}

async fn listen(hub: &Hub, shutdown_rx: &mut mpsc::Receiver<()>) {
    let mut backoff_ms: u64 = 1000;
    const MAX_BACKOFF_MS: u64 = 30_000;

    loop {
        match hub.client.connect_websocket().await {
            Ok(mut read) => {
                backoff_ms = 1000; // Reset on successful connect

                loop {
                    tokio::select! {
                        msg = read.next() => {
                            match msg {
                                Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                                    handle_ws_message(hub, &text).await;
                                }
                                Some(Ok(_)) => {} // Ignore non-text messages
                                Some(Err(e)) => {
                                    error!("WebSocket error: {}", e);
                                    break; // Reconnect
                                }
                                None => {
                                    error!("WebSocket stream ended");
                                    break; // Reconnect
                                }
                            }
                        }
                        _ = shutdown_rx.recv() => {
                            return; // Clean shutdown
                        }
                    }
                }
            }
            Err(e) => {
                let err_msg = e.to_string();
                // Stop retrying on auth failures
                if err_msg.contains("authentication failed") || err_msg.contains("HTTP 401") {
                    error!("WebSocket auth failed, stopping listener: {}", e);
                    return;
                }
                error!("WebSocket connection failed: {}", e);
            }
        }

        // Exponential backoff before reconnect
        tokio::select! {
            _ = tokio::time::sleep(tokio::time::Duration::from_millis(backoff_ms)) => {}
            _ = shutdown_rx.recv() => { return; }
        }
        backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
    }
}

async fn handle_ws_message(hub: &Hub, text: &str) {
    let Ok(event) = serde_json::from_str::<WsEvent>(text) else {
        return;
    };

    // Only handle "posted" events
    if event.event.as_deref() != Some("posted") {
        return;
    }

    let Some(ref data) = event.data else {
        return;
    };

    // data.post is a JSON string (double-encoded) — parse it
    let Some(post_str) = data.get("post").and_then(|v| v.as_str()) else {
        return;
    };
    let Ok(post) = serde_json::from_str::<MattermostPost>(post_str) else {
        error!("Failed to parse post from WebSocket event");
        return;
    };

    // Skip bot's own messages
    if post.user_id == hub.bot_user_id {
        return;
    }

    let channel_type = data.get("channel_type").and_then(|v| v.as_str());
    let addressed = Addressed::of(&post, channel_type, &hub.bot_username);
    let targets: Vec<(String, ModularAgent)> = hub
        .subscribers
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, subscriber)| subscriber.wants(&post.channel_id, addressed))
        .map(|(module_id, subscriber)| (module_id.clone(), subscriber.ma.clone()))
        .collect();
    if targets.is_empty() {
        return;
    }

    // Download image if present
    #[cfg(feature = "image")]
    let image = download_first_image_sync(&hub.client, &post);
    #[cfg(not(feature = "image"))]
    let image: Option<PhotonImage> = None;

    let Some(output) = post_to_listener_output(&post, addressed, image) else {
        return;
    };
    for (module_id, ma) in targets {
        if let Err(e) = ma
            .send_module_out(
                module_id,
                ModuleContext::new(),
                PORT_VALUE.to_string(),
                output.clone(),
            )
            .await
        {
            error!("Failed to output message: {}", e);
        }
    }
}

#[cfg(feature = "image")]
fn download_first_image_sync(
    client: &MattermostClient,
    post: &MattermostPost,
) -> Option<PhotonImage> {
    if post.file_ids.is_empty() {
        return None;
    }

    let client = client.clone();
    let file_ids = post.file_ids.clone();

    // Use block_in_place to call async from sync context within tokio
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            for file_id in &file_ids {
                let Ok(info) = client.get_file_info(file_id).await else {
                    continue;
                };
                if !info.mime_type.starts_with("image/") {
                    continue;
                }
                match client.download_file(file_id).await {
                    Ok(bytes) => {
                        let image = PhotonImage::new_from_byteslice(bytes);
                        return Some(image);
                    }
                    Err(e) => {
                        error!("Failed to download image: {}", e);
                        continue;
                    }
                }
            }
            None
        })
    })
}

fn post_to_listener_output(
    post: &MattermostPost,
    addressed: Addressed,
    #[allow(unused_variables)] image: Option<PhotonImage>,
) -> Option<Value> {
    let text = post.message.clone();
    let channel = post.channel_id.clone();
    let post_id = post.id.clone();
    let root_id = if post.root_id.is_empty() {
        None
    } else {
        Some(post.root_id.clone())
    };
    let thread = root_id.clone().unwrap_or_else(|| post_id.clone());
    let user = post.user_id.clone();

    #[cfg(feature = "image")]
    {
        let mut message = Message::user(text);
        message.image = image.map(Arc::new);

        let mut obj = im::HashMap::new();
        obj.insert("message".into(), Value::message(message));
        obj.insert("user".into(), Value::string(user));
        obj.insert("channel".into(), Value::string(channel));
        obj.insert("post_id".into(), Value::string(post_id));
        obj.insert("thread".into(), Value::string(thread));
        if let Some(root_id) = root_id {
            obj.insert("root_id".into(), Value::string(root_id));
        }
        obj.insert("mentioned".into(), Value::boolean(addressed.mentioned));
        obj.insert("direct".into(), Value::boolean(addressed.direct));
        Some(Value::object(obj))
    }

    #[cfg(not(feature = "image"))]
    {
        let message = Message::user(text);

        let mut obj = im::HashMap::new();
        obj.insert("message".into(), Value::message(message));
        obj.insert("user".into(), Value::string(user));
        obj.insert("channel".into(), Value::string(channel));
        obj.insert("post_id".into(), Value::string(post_id));
        obj.insert("thread".into(), Value::string(thread));
        if let Some(root_id) = root_id {
            obj.insert("root_id".into(), Value::string(root_id));
        }
        obj.insert("mentioned".into(), Value::boolean(addressed.mentioned));
        obj.insert("direct".into(), Value::boolean(addressed.direct));
        Some(Value::object(obj))
    }
}

// ---------------------------------------------------------------------------
// MattermostToMessageModule
// ---------------------------------------------------------------------------

/// Module for converting Mattermost messages to LLM Message format.
///
/// Converts Mattermost message objects (with `text`, `user`, `channel`, `post_id` fields)
/// into Value::Message format suitable for LLM modules.
///
/// # Ports
/// - Input `value`: Single message object or array of message objects
/// - Output `message`: Value::Message or array of Value::Message
#[modular_agent(
    title = "ToMessage",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_MESSAGE],
)]
struct MattermostToMessageModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for MattermostToMessageModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        if value.is_array() {
            let arr = value.as_array().unwrap();
            let messages: im::Vector<Value> = arr
                .iter()
                .filter_map(|v| value_to_message(v).ok())
                .map(Value::message)
                .collect();
            self.output(ctx, PORT_MESSAGE, Value::array(messages)).await
        } else {
            let message = value_to_message(&value)?;
            self.output(ctx, PORT_MESSAGE, Value::message(message))
                .await
        }
    }
}

fn value_to_message(value: &Value) -> Result<Message> {
    match value {
        Value::String(s) => Ok(Message::user(s.to_string())),
        Value::Message(msg) => Ok(Message::clone(msg)),
        Value::Object(obj) => {
            // New format: check for "message" field first
            if let Some(msg) = obj.get("message").and_then(|v| v.as_message()) {
                return Ok(Message::clone(msg));
            }
            // Legacy format: use "text" field
            let text = obj
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Ok(Message::user(text))
        }
        _ => Err(Error::InvalidValue(
            "Expected string, message, or object for Mattermost message".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::error::TryRecvError;

    use modular_agent_core::{ContentBlock, MessageContent};

    use super::*;

    type Opened = Mutex<Vec<mpsc::Receiver<()>>>;

    /// Puts a node on the hub of `server`, opening a hub that records its
    /// shutdown receiver in `opened` instead of connecting.
    async fn join(
        ma: &ModularAgent,
        server: &str,
        module_id: &str,
        opened: &Opened,
    ) -> Subscription {
        let subscriber = Subscriber {
            ma: ma.clone(),
            channel_filter: None,
            all: false,
        };
        let key = (server.to_string(), "token".to_string());
        subscribe(ma, key, module_id.to_string(), subscriber, || async {
            let client = ma
                .resource(server.to_string(), || async {
                    MattermostClient::new("http://localhost", "token")
                })
                .await?;
            let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
            opened.lock().unwrap().push(shutdown_rx);
            Ok(HubEntry {
                hub: Arc::new(Hub::new(client, "bot-id".to_string(), "bot".to_string())),
                _shutdown_tx: shutdown_tx,
            })
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn nodes_with_the_same_key_share_one_connection() {
        let (ma, opened) = (ModularAgent::new(), Opened::default());
        let a = join(&ma, "share", "a", &opened).await;
        let b = join(&ma, "share", "b", &opened).await;

        assert_eq!(opened.lock().unwrap().len(), 1);
        assert!(Arc::ptr_eq(&a.entry.hub, &b.entry.hub));
        assert_eq!(a.entry.hub.subscribers.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn nodes_with_different_keys_get_their_own_connection() {
        let (ma, opened) = (ModularAgent::new(), Opened::default());
        let a = join(&ma, "own-1", "a", &opened).await;
        let b = join(&ma, "own-2", "b", &opened).await;

        assert_eq!(opened.lock().unwrap().len(), 2);
        assert!(!Arc::ptr_eq(&a.entry.hub, &b.entry.hub));
    }

    #[tokio::test]
    async fn the_connection_closes_when_the_last_node_leaves() {
        let (ma, opened) = (ModularAgent::new(), Opened::default());
        let a = join(&ma, "close", "a", &opened).await;
        let b = join(&ma, "close", "b", &opened).await;

        drop(a);
        assert_eq!(
            opened.lock().unwrap()[0].try_recv(),
            Err(TryRecvError::Empty)
        );
        assert_eq!(b.entry.hub.subscribers.lock().unwrap().len(), 1);

        drop(b);
        assert_eq!(
            opened.lock().unwrap()[0].try_recv(),
            Err(TryRecvError::Disconnected)
        );

        let _c = join(&ma, "close", "c", &opened).await;
        assert_eq!(opened.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_connection_that_ended_is_not_joined() {
        let (ma, opened) = (ModularAgent::new(), Opened::default());
        let a = join(&ma, "ended", "a", &opened).await;
        // What `run_connection` does when its loop ends.
        a.entry.hub.ended.store(true, Ordering::Release);

        let b = join(&ma, "ended", "b", &opened).await;
        assert_eq!(opened.lock().unwrap().len(), 2);
        assert!(!Arc::ptr_eq(&a.entry.hub, &b.entry.hub));

        // Leaving the ended hub must not close the one that replaced it.
        drop(a);
        assert_eq!(
            opened.lock().unwrap()[1].try_recv(),
            Err(TryRecvError::Empty)
        );
    }

    fn thread_of(id: &str, root_id: &str) -> Option<String> {
        let post = MattermostPost {
            id: id.to_string(),
            message: "hi".to_string(),
            user_id: "user".to_string(),
            channel_id: "channel".to_string(),
            root_id: root_id.to_string(),
            create_at: 0,
            file_ids: Vec::new(),
            metadata: None,
        };
        let Some(Value::Object(obj)) = post_to_listener_output(&post, Addressed::default(), None)
        else {
            return None;
        };
        obj.get("thread").and_then(|v| v.as_str()).map(String::from)
    }

    #[test]
    fn thread_is_the_root_of_a_reply_and_the_post_itself_otherwise() {
        assert_eq!(thread_of("reply", "root").as_deref(), Some("root"));
        assert_eq!(thread_of("root", "").as_deref(), Some("root"));
    }

    #[test]
    fn a_listener_value_with_the_reply_in_message_goes_back_to_its_thread() {
        let post = MattermostPost {
            id: "reply".to_string(),
            message: "hi".to_string(),
            user_id: "user".to_string(),
            channel_id: "channel".to_string(),
            root_id: "root".to_string(),
            create_at: 0,
            file_ids: Vec::new(),
            metadata: None,
        };
        let Some(Value::Object(mut obj)) =
            post_to_listener_output(&post, Addressed::default(), None)
        else {
            panic!("the Listener emits an object");
        };
        let mut reply = Message::assistant(String::new());
        reply.content = MessageContent::Blocks(vec![
            ContentBlock::Thinking {
                thinking: "pondering".to_string(),
                signature: None,
                redacted: false,
            },
            ContentBlock::Text {
                text: "answer".to_string(),
            },
        ]);
        obj.insert("message".into(), Value::message(reply));
        let value = Value::Object(obj);

        let outgoing = Outgoing::from_value(&value);
        assert_eq!(outgoing.channel.as_deref(), Some("channel"));
        assert_eq!(outgoing.thread.as_deref(), Some("root"));
        let body = outgoing.body.expect("the object has a message");
        assert_eq!(body_text(body, false), "answer");
    }

    #[test]
    fn a_value_other_than_an_object_is_the_body_and_names_no_place() {
        let value = Value::string("hello");
        let outgoing = Outgoing::from_value(&value);
        assert_eq!(
            outgoing.body.map(|body| body_text(body, false)).as_deref(),
            Some("hello")
        );
        assert_eq!(outgoing.channel, None);
        assert_eq!(outgoing.thread, None);
    }

    #[test]
    fn an_object_without_message_has_nothing_to_post() {
        let value = Value::from_json(serde_json::json!({"channel": "c", "thread": ""}))
            .expect("plain JSON converts");
        let outgoing = Outgoing::from_value(&value);
        assert!(outgoing.body.is_none());
        assert_eq!(outgoing.channel.as_deref(), Some("c"));
        assert_eq!(outgoing.thread, None);
    }

    #[test]
    fn a_mention_is_the_username_on_its_own() {
        assert!(mentions_username("@bot hi", "bot"));
        assert!(mentions_username("hi @Bot.", "bot"));
        assert!(mentions_username("hi @bot, there", "bot"));
        assert!(!mentions_username("@botx hi", "bot"));
        assert!(!mentions_username("@bot.x hi", "bot"));
        assert!(!mentions_username("mail a@bot", "bot"));
        assert!(!mentions_username("@all hi", "bot"));
        assert!(!mentions_username("@channel hi", "bot"));
    }

    #[test]
    fn a_node_takes_only_addressed_posts_unless_it_takes_all() {
        let ma = ModularAgent::new();
        let subscriber = |all| Subscriber {
            ma: ma.clone(),
            channel_filter: None,
            all,
        };
        let not_addressed = Addressed::default();
        let direct = Addressed {
            mentioned: false,
            direct: true,
        };

        assert!(!subscriber(false).wants("channel", not_addressed));
        assert!(subscriber(false).wants("channel", direct));
        assert!(subscriber(true).wants("channel", not_addressed));
    }
}
