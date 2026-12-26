#![recursion_limit = "256"]
use std::io::{self, BufRead, Write as IoWrite};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use grammers_client::client::UpdatesConfiguration;
use grammers_client::media::Media;
use grammers_client::message::Message as TgMessage;
use grammers_client::peer::Peer;
use grammers_client::tl;
use grammers_client::update::Update;
use grammers_client::{Client as TgClient, InvocationError, SenderPool, SignInError};
use grammers_session::storages::SqliteSession;
use grammers_session::types::PeerId;
use grammers_session::updates::UpdatesLike;
use mxbot_common::{
    config::{MatrixConfig, SecurityConfig},
    dispatch::InboundBuilder,
    format::{html_escape, Message},
    ledger::{part_of, FromOutbox, Ledger},
    matrix_sdk::{ruma::OwnedRoomId, Client},
    media,
    outbox::{json::JsonStore, Outbox, Outgoing, Policy, Row},
    persist::{IfDamaged, JsonFile, NotSaved},
    retry::Backoff,
    supervise::{report, supervise, supervise_ticking, Alive},
    Bot,
};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio::{fs, time::sleep, time::Duration};
use tracing::{error, info, warn};

// ── Config ────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct Config {
    telegram: TelegramConfig,
    matrix: MatrixConfig,
    #[serde(default)]
    security: SecurityConfig,
}

#[derive(Deserialize)]
struct TelegramConfig {
    api_id: i32,
    api_hash: String,
    phone: String,
    channel: String,
    /// How many recent messages to send on the very first run (0 = none).
    #[serde(default = "default_history_limit")]
    history_limit: usize,
    /// Edits and deletions in the channel are followed in the Matrix rooms.
    #[serde(default = "on")]
    follow_edits: bool,
    /// A picture, video or file and its caption are one Matrix event; off: the file, then the
    /// caption as a text of its own (as before).
    #[serde(default = "on")]
    caption_with_media: bool,
}

fn default_history_limit() -> usize {
    50
}

fn on() -> bool {
    true
}

/// What the mirror does beyond posting new messages ([`TelegramConfig`]).
#[derive(Clone, Copy, Debug)]
struct Mirroring {
    follow_edits: bool,
    caption_with_media: bool,
}

impl From<&TelegramConfig> for Mirroring {
    fn from(config: &TelegramConfig) -> Self {
        Self {
            follow_edits: config.follow_edits,
            caption_with_media: config.caption_with_media,
        }
    }
}

/// How long the mirror knows where a message went (its sent outbox rows), so that an edit or a
/// deletion on Telegram reaches it: Telegram lets a channel edit a post for good, people
/// correct one within hours or days. 30 days, at most this many rows (posts, edits and
/// redactions in every room; about 30 days of 30 posts a day in two rooms). Older ones are
/// left as they are.
const KEEP_MIRRORED: Duration = Duration::from_secs(30 * 24 * 3600);
const MAX_MIRRORED: usize = 2000;

/// The outbox's policy: with edits followed, sent rows are kept [`KEEP_MIRRORED`]; else as
/// before (the outbox's default).
fn outbox_policy(mirroring: Mirroring) -> Policy {
    match mirroring.follow_edits {
        true => Policy {
            keep_sent: KEEP_MIRRORED,
            max_sent: MAX_MIRRORED,
            ..Policy::default()
        },
        false => Policy::default(),
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn prompt(msg: &str) -> String {
    print!("{msg}");
    io::stdout().flush().unwrap();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).unwrap();
    line.trim().to_owned()
}

/// Append `text` HTML-escaped, newlines as `<br>`.
fn push_text(out: &mut String, text: &str) {
    out.push_str(&html_escape(text).replace('\n', "<br>"));
}

/// The href for a URL Telegram found in plain text: `example.com/x` (no scheme) would be a
/// relative link in a Matrix client, so it gets `https://`.
fn link_target(url: &str) -> String {
    if url.contains("://") || url.starts_with("mailto:") || url.starts_with("tg:") {
        url.to_owned()
    } else {
        format!("https://{url}")
    }
}

/// Convert Telegram message text + entities to Matrix-compatible HTML.
/// Telegram entity offsets are UTF-16 code unit positions; they come from the network and
/// are clamped to the text (and to whole characters), so a bad entity never panics.
fn entities_to_html(text: &str, entities: &[tl::enums::MessageEntity]) -> String {
    use std::cmp::Reverse;
    use tl::enums::MessageEntity as E;

    let utf16: Vec<u16> = text.encode_utf16().collect();
    let len = utf16.len();
    let is_low_surrogate = |pos: usize| pos < len && (0xDC00..=0xDFFF).contains(&utf16[pos]);
    // A position inside a surrogate pair moves before the pair (start) or after it (end).
    let clamp = |raw: i64, is_start: bool| -> usize {
        let pos = raw.clamp(0, len as i64) as usize;
        match (is_low_surrogate(pos), is_start) {
            (true, true) => pos - 1,
            (true, false) => pos + 1,
            (false, _) => pos,
        }
    };

    struct Span {
        start: usize,
        end: usize,
        open: String,
        close: &'static str,
    }
    let mut spans: Vec<Span> = Vec::new();
    for entity in entities {
        let (offset, length, open, close): (i32, i32, String, &'static str) = match entity {
            E::Bold(e) => (e.offset, e.length, "<strong>".into(), "</strong>"),
            E::Italic(e) => (e.offset, e.length, "<em>".into(), "</em>"),
            E::Code(e) => (e.offset, e.length, "<code>".into(), "</code>"),
            E::Pre(e) => (e.offset, e.length, "<pre><code>".into(), "</code></pre>"),
            E::Strike(e) => (e.offset, e.length, "<del>".into(), "</del>"),
            E::Underline(e) => (e.offset, e.length, "<u>".into(), "</u>"),
            E::Spoiler(e) => (
                e.offset,
                e.length,
                r#"<span data-mx-spoiler="">"#.into(),
                "</span>",
            ),
            E::Blockquote(e) => (e.offset, e.length, "<blockquote>".into(), "</blockquote>"),
            E::TextUrl(e) => (
                e.offset,
                e.length,
                format!("<a href=\"{}\">", html_escape(&e.url)),
                "</a>",
            ),
            E::Url(e) => {
                let start = clamp(i64::from(e.offset), true);
                let end = clamp(i64::from(e.offset) + i64::from(e.length), false);
                let url = link_target(&String::from_utf16_lossy(&utf16[start..end.max(start)]));
                (
                    e.offset,
                    e.length,
                    format!("<a href=\"{}\">", html_escape(&url)),
                    "</a>",
                )
            }
            _ => continue,
        };
        let start = clamp(i64::from(offset), true);
        let end = clamp(i64::from(offset) + i64::from(length), false);
        if end > start {
            spans.push(Span {
                start,
                end,
                open,
                close,
            });
        }
    }

    // Tag events by position. At one position closes come before opens; nested spans close
    // inner first (the one opened later) and open outer first (the longer one).
    let mut events: Vec<(usize, u8, Reverse<usize>, i64, &str)> = Vec::new();
    for (idx, span) in spans.iter().enumerate() {
        events.push((span.start, 1, Reverse(span.end), idx as i64, &span.open));
        events.push((span.end, 0, Reverse(span.start), -(idx as i64), span.close));
    }
    events.sort_by_key(|&(pos, kind, order, idx, _)| (pos, kind, order, idx));

    let mut result = String::new();
    let mut pos = 0;
    for (at, _, _, _, tag) in events {
        if at > pos {
            push_text(&mut result, &String::from_utf16_lossy(&utf16[pos..at]));
            pos = at;
        }
        result.push_str(tag);
    }
    push_text(&mut result, &String::from_utf16_lossy(&utf16[pos..]));
    result
}

/// Build (plain_text, html) from a Telegram message.
/// Returns None if the message has no text content.
fn format_message(
    text: &str,
    entities: Option<&Vec<tl::enums::MessageEntity>>,
) -> Option<(String, String)> {
    if text.is_empty() {
        return None;
    }
    let plain = text.to_owned();
    let html = match entities {
        Some(ents) if !ents.is_empty() => entities_to_html(text, ents),
        _ => {
            let mut html = String::new();
            push_text(&mut html, text);
            html
        }
    };
    Some((plain, html))
}

/// The text of a Telegram message as a Matrix message: Telegram's formatting as HTML, the text
/// itself escaped; it notifies nobody (what a text part sends, in the tests).
#[cfg(test)]
fn text_message(text: &str, entities: Option<&Vec<tl::enums::MessageEntity>>) -> Option<Message> {
    format_message(text, entities).as_ref().map(as_text)
}

/// A formatted text (plain, HTML) as a Matrix message.
fn as_text((plain, html): &(String, String)) -> Message {
    Message::html(plain.clone(), html.clone())
}

/// What the bot posted of each Telegram message, where: the sent rows of its outbox
/// (`tg:<message>:<part>:<room>`, the keys it has always used).
type Mirrored = Ledger<FromOutbox<JsonStore>>;

/// The ledger of the channel `channel` over `outbox`: its name is in the transaction IDs, so
/// the same message number of another channel is another message.
fn mirrored(channel: &str, outbox: &Outbox<JsonStore>) -> Mirrored {
    Ledger::new(format!("telegram:{channel}"), FromOutbox(outbox.clone()))
}

/// The ledger's key of Telegram message `msg_id`.
fn source(msg_id: i32) -> String {
    format!("tg:{msg_id}")
}

// ── Reliability helpers ──────────────────────────────────────────────────────

/// Classifies a Telegram [`InvocationError`] as permanent (retrying is
/// pointless, e.g. the account was logged out or banned) vs transient
/// (network hiccup, temporary server issue: safe to retry indefinitely).
fn is_terminal_telegram_error(err: &InvocationError) -> bool {
    match err {
        InvocationError::Rpc(rpc) => matches!(
            rpc.name.as_str(),
            "AUTH_KEY_UNREGISTERED"
                | "AUTH_KEY_INVALID"
                | "AUTH_KEY_PERM_EMPTY"
                | "SESSION_REVOKED"
                | "SESSION_EXPIRED"
                | "USER_DEACTIVATED"
                | "USER_DEACTIVATED_BAN"
                | "PHONE_NUMBER_BANNED"
        ),
        _ => false,
    }
}

/// (Re)builds a Telegram connection: a fresh [`SenderPool`], its client
/// handle, and the raw update receiver. The pool's driver task is spawned
/// and supervised here. If it ever exits, that is logged instead of silently
/// vanishing, and the closed `updates` channel is what lets
/// [`InvocationError::Dropped`] surface to callers so they know to reconnect.
/// A panic in the transport layer ends this task the same way (Rust prints the panic
/// instead of the line below).
fn spawn_sender_pool(
    session: &Arc<SqliteSession>,
    api_id: i32,
) -> (TgClient, mpsc::UnboundedReceiver<UpdatesLike>) {
    let SenderPool {
        runner,
        updates,
        handle,
    } = SenderPool::new(Arc::clone(session), api_id);
    let tg = TgClient::new(handle);
    tokio::spawn(async move {
        runner.run().await;
        error!(
            "Telegram connection pool task exited unexpectedly: Telegram updates will reconnect"
        );
    });
    (tg, updates)
}

// ── Last-ID persistence ───────────────────────────────────────────────────────

/// The last mirrored message ID, in `store/last_message_id` (the number as text, which is
/// JSON). A file that is not a number is moved aside and counts as a first run, like no file.
#[derive(Clone)]
struct LastId {
    file: JsonFile<i32>,
}

impl LastId {
    async fn open(path: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            file: JsonFile::open(path, IfDamaged::Quarantine).await?,
        })
    }

    /// The last mirrored message ID; 0 when nothing was mirrored yet (also for a negative one,
    /// which no channel has).
    async fn get(&self) -> i32 {
        self.file.read(|id| *id).max(0)
    }

    /// Remember `id` as mirrored. A failed save is logged: the next one carries it.
    async fn set(&self, id: i32) {
        self.file
            .change(|last| *last = id)
            .await
            .unwrap_or_else(NotSaved::logged);
    }
}

/// Channel message IDs only grow: one at or below the last mirrored ID was sent already.
fn is_new_message(msg_id: i32, last_forwarded: i32) -> bool {
    msg_id > last_forwarded
}

// ── History backfill ──────────────────────────────────────────────────────────

/// How many messages mirrored before a (re)connect are looked at for edits made while the bot
/// was not listening.
const EDIT_LOOKBACK: usize = 50;

/// Fetch and forward messages that arrived since `last_id`.
/// On first run (last_id == 0) caps at `history_limit` messages.
/// Messages are fetched newest-first and sent oldest-first.
/// With edits followed, the [`EDIT_LOOKBACK`] messages before them are looked at too: an edit
/// made while the bot was not listening is followed now (each edit once).
#[allow(clippy::too_many_arguments)]
async fn backfill(
    tg: &TgClient,
    channel_peer: &grammers_client::peer::Peer,
    matrix: &Bot,
    ledger: &Mirrored,
    last_id: i32,
    history_limit: usize,
    last: &LastId,
    mirroring: Mirroring,
    versions: &Versions,
) -> Result<()> {
    let is_first_run = last_id == 0;

    if is_first_run && history_limit == 0 {
        return Ok(());
    }

    let peer_ref = channel_peer
        .to_ref()
        .await
        .map_err(|e| anyhow::anyhow!("Could not look up the channel peer: {e}"))?
        .context("Channel peer has no access hash: cannot fetch history")?;

    info!(
        "Fetching history (last_id={last_id}, history_limit={history_limit}, first_run={is_first_run})"
    );

    let mut iter = tg.iter_messages(peer_ref);
    let mut batch: Vec<TgMessage> = Vec::new();
    // mirrored before, edited since
    let mut edited: Vec<TgMessage> = Vec::new();
    let mut looked_back = 0;

    while let Some(msg) = iter.next().await? {
        if msg.id() <= last_id {
            // already sent everything newer than this
            if !mirroring.follow_edits || looked_back >= EDIT_LOOKBACK {
                break;
            }
            looked_back += 1;
            if msg.edit_date().is_some() {
                edited.push(msg);
            }
            continue;
        }
        batch.push(msg);
        if is_first_run && batch.len() >= history_limit {
            break;
        }
    }

    if batch.is_empty() {
        info!("No new history to backfill");
    } else {
        info!("Backfilling {} messages", batch.len());
        // Reverse: send oldest first
        batch.reverse();
        for msg in &batch {
            versions.read(msg);
            forward_message(tg, matrix, ledger, msg, mirroring).await;
            last.set(msg.id()).await;
        }
        info!("Backfill complete");
    }
    for msg in edited.iter().rev() {
        edit_message(tg, ledger, msg, last_id, mirroring, versions).await;
    }
    Ok(())
}

// ── Matrix helpers ────────────────────────────────────────────────────────────

/// Cap on how much of a single Telegram media item we'll buffer in memory
/// before giving up on it. Prevents one oversized attachment (or a runaway
/// stream) from ballooning the process's memory usage; most homeservers
/// reject uploads well below this anyway.
const MAX_MEDIA_BYTES: usize = 100 * 1024 * 1024;

/// How often the outbox is looked at without a new message (a part waiting for the
/// homeserver, or for a room).
const OUTBOX_CHECK: Duration = Duration::from_secs(30);

/// The Telegram side must be listening (or forwarding) at least once in this time, else
/// the heartbeat stops. Generous: a reconnect backs off up to two minutes, one message's
/// backfill or a FLOOD_WAIT can take a while.
const TELEGRAM_ALIVE_WITHIN: Duration = Duration::from_secs(30 * 60);

/// How often the Telegram side ticks while it waits for the next update.
const TELEGRAM_TICK_INTERVAL: Duration = Duration::from_secs(60);

/// A Telegram media item, downloaded once for all rooms.
struct PreparedMedia {
    filename: String,
    mime: mime::Mime,
    bytes: Vec<u8>,
    /// Pixel size of an image; 0 = unknown.
    width: u32,
    height: u32,
}

impl PreparedMedia {
    fn new(filename: String, mime: mime::Mime, bytes: Vec<u8>) -> Self {
        let (width, height) = if mime.type_() == mime::IMAGE {
            media_dimensions(&bytes)
        } else {
            (0, 0)
        };
        Self {
            filename,
            mime,
            bytes,
            width,
            height,
        }
    }

    /// The file to send: images with their pixel size, audio and video played in the
    /// timeline (as the SDK's `send_attachment` sent them), the file name as body.
    fn attachment(&self) -> media::Attachment {
        media::Attachment::new(self.filename.clone(), self.mime.clone(), self.bytes.clone())
            .dimensions(self.width, self.height)
            .playable()
    }

    /// The file with `text` (plain, HTML) as its caption: the caption is the body, the file
    /// name `filename`.
    fn with_caption(&self, text: Option<&(String, String)>) -> Message {
        let attachment = match text {
            Some((plain, html)) => self.attachment().caption_html(plain, html),
            None => self.attachment(),
        };
        Message::file(Arc::new(attachment))
    }
}

/// The messages a Telegram message posts: its file with the text as caption (one event), or,
/// with `caption_with_media` off or without a file, the file and the text apart.
fn post_parts(
    media: Option<&PreparedMedia>,
    text: Option<&(String, String)>,
    caption_with_media: bool,
) -> (Option<Message>, Option<Message>) {
    match media {
        Some(media) if caption_with_media => (Some(media.with_caption(text)), None),
        Some(media) => (Some(media.with_caption(None)), text.map(as_text)),
        None => (None, text.map(as_text)),
    }
}

/// Download a Telegram media item; `None` for media without a file (polls, contacts, geo,
/// ...) and when the download fails or is too large (logged).
async fn download_media(tg: &TgClient, media: &Media, tg_msg_id: i32) -> Option<PreparedMedia> {
    let (mime_str, filename) = match media {
        Media::Photo(_) => ("image/jpeg".to_owned(), "photo.jpg".to_owned()),
        Media::Document(doc) => {
            let m = doc
                .mime_type()
                .unwrap_or("application/octet-stream")
                .to_owned();
            let n = doc
                .name()
                .filter(|s| !s.is_empty())
                .unwrap_or("file")
                .to_owned();
            (m, n)
        }
        Media::Sticker(s) => {
            let m = s.document.mime_type().unwrap_or("image/webp").to_owned();
            (m, "sticker.webp".to_owned())
        }
        _ => return None,
    };

    let mime: mime::Mime = match mime_str.parse() {
        Ok(m) => m,
        Err(e) => {
            warn!(
                tg_msg_id,
                "Invalid MIME type '{mime_str}': {e}, sending as a file"
            );
            mime::APPLICATION_OCTET_STREAM
        }
    };

    // Download to memory, bailing out if the item is larger than we're willing to buffer.
    let mut iter = tg.iter_download(media);
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        match iter.next().await {
            Ok(Some(chunk)) => {
                if bytes.len() + chunk.len() > MAX_MEDIA_BYTES {
                    warn!(
                        tg_msg_id,
                        limit_bytes = MAX_MEDIA_BYTES,
                        "Media exceeds size limit: skipping attachment"
                    );
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                warn!(tg_msg_id, "Failed to download media: {e}");
                return None;
            }
        }
    }
    (!bytes.is_empty()).then(|| PreparedMedia::new(filename, mime, bytes))
}

/// The outbox rows of Telegram message `msg_id` for `rooms`: in each room its media (above,
/// as in Telegram), then its text or caption. One dedup key per message, part and room, and a
/// transaction ID from them ([`Ledger::post`]): the same message queued again (a backfill after
/// a restart repeats what was queued before the last ID was written) posts nothing twice.
fn message_rows(
    ledger: &Mirrored,
    msg_id: i32,
    media: Option<&Message>,
    text: Option<&Message>,
    rooms: &[OwnedRoomId],
) -> Vec<Outgoing> {
    let mut rows = Vec::new();
    for room in rooms {
        for (part, message) in [("media", media), ("text", text)] {
            if let Some(message) = message {
                rows.push(ledger.post(&source(msg_id), part, room, message));
            }
        }
    }
    rows
}

/// Extract pixel dimensions from image bytes without full decode.
/// Supports JPEG, PNG, and WebP (Telegram's three image formats).
/// Returns (0, 0) on failure. Callers treat 0 as "unknown".
fn media_dimensions(data: &[u8]) -> (u32, u32) {
    use std::io::Cursor;
    image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok())
        .unwrap_or((0, 0))
}

/// How many messages [`Versions`] remembers.
const VERSIONS_KEPT: usize = 500;

/// The version of each Telegram message forwarded in this run that its messages in Matrix were
/// made from: the time of its last edit then, or of its post (Unix seconds). The time a row
/// was queued at does not say it: a file takes its time to download, and an edit made
/// meanwhile is newer than what was queued after it. Not kept over a restart (the time a row
/// was queued at decides then, as before), and only for the last [`VERSIONS_KEPT`] messages.
#[derive(Default)]
struct Versions(std::sync::Mutex<std::collections::BTreeMap<i32, i64>>);

impl Versions {
    /// `msg` is forwarded as it is now.
    fn read(&self, msg: &TgMessage) {
        self.note(
            msg.id(),
            msg.edit_date().unwrap_or_else(|| msg.date()).timestamp(),
        );
    }

    fn note(&self, msg_id: i32, as_of: i64) {
        let mut versions = self.0.lock().unwrap_or_else(|e| e.into_inner());
        versions.insert(msg_id, as_of);
        while versions.len() > VERSIONS_KEPT {
            versions.pop_first();
        }
    }

    fn of(&self, msg_id: i32) -> Option<i64> {
        let versions = self.0.lock().unwrap_or_else(|e| e.into_inner());
        versions.get(&msg_id).copied()
    }
}

/// Whether `row` shows the Telegram message as it is since `edited` already: its messages were
/// made from that version or a newer one, or, where this run does not know the version, the
/// row was queued after the edit.
fn shows_edit(row: &Row, edited: &Edited) -> bool {
    match edited.shown {
        Some(as_of) => as_of >= edited.at,
        None => row.created_at > u64::try_from(edited.at).unwrap_or(0),
    }
}

/// Forward one Telegram message (text and/or media) to all broadcast rooms: into the
/// outbox, which posts it (`deliver_forever`) and keeps it on disk until then, so a homeserver
/// that is away, or a restart, loses nothing. A part that waits holds the parts behind it in
/// its room only.
async fn forward_message(
    tg: &TgClient,
    matrix: &Bot,
    ledger: &Mirrored,
    msg: &TgMessage,
    mirroring: Mirroring,
) {
    let msg_id = msg.id();
    let media = match msg.media() {
        Some(media) => download_media(tg, &media, msg_id).await,
        None => None,
    };
    let text = format_message(msg.text(), msg.fmt_entities());
    // a file is uploaded when its row goes out, once per kind (plain, encrypted) in a round
    let (media, text) = post_parts(media.as_ref(), text.as_ref(), mirroring.caption_with_media);
    if media.is_none() && text.is_none() {
        return;
    }
    let rooms: Vec<OwnedRoomId> = matrix
        .broadcast_rooms()
        .iter()
        .map(|room| room.room_id().to_owned())
        .collect();
    if rooms.is_empty() {
        warn!(
            tg_msg_id = msg_id,
            "telegram->matrix: no joined Matrix rooms, message dropped"
        );
        return;
    }
    let FromOutbox(outbox) = ledger.store();
    for row in message_rows(ledger, msg_id, media.as_ref(), text.as_ref(), &rooms) {
        if let Err(e) = outbox.enqueue(row).await {
            error!(
                tg_msg_id = msg_id,
                "telegram->matrix: could not keep a part to send: {e:#}"
            );
        }
    }
}

/// A Telegram message as it is after an edit.
struct Edited {
    id: i32,
    /// When it was edited (Unix seconds): the revision of its messages in Matrix.
    at: i64,
    /// Its text (plain, HTML), if it has one.
    text: Option<(String, String)>,
    /// The version its messages in Matrix were made from ([`Versions`]), if this run
    /// forwarded it.
    shown: Option<i64>,
}

/// Follow `edited` in the Matrix rooms, when edits are followed: each message mirrored of it
/// that shows an older version ([`shows_edit`]) is edited to the new one (quietly, through the
/// outbox: it waits for the homeserver and survives a restart), each once per edit. `download`
/// fetches its file, only when one of its messages is a file. How many edits were queued;
/// nothing for a message the bot does not know (any more).
async fn follow_edit<F, Fut>(
    ledger: &Mirrored,
    edited: Edited,
    mirroring: Mirroring,
    download: F,
) -> Result<usize>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<PreparedMedia>>,
{
    if !mirroring.follow_edits {
        return Ok(0);
    }
    let source = source(edited.id);
    let revision = edited.at.to_string();
    if ledger.edits_queued(&source, &revision).await? {
        return Ok(0);
    }
    let messages = ledger.messages(&source).await?;
    let parts: Vec<(String, &Row)> = messages
        .iter()
        .map(|row| (part_of(&row.key, &source, &row.room), row))
        .collect();
    if parts.is_empty() {
        return Ok(0);
    }
    let media = match parts.iter().any(|(part, _)| part == "media") {
        true => download().await,
        false => None,
    };
    // the rooms where file and caption are two messages (posted so before, or switched off)
    let apart: Vec<OwnedRoomId> = parts
        .iter()
        .filter(|(part, _)| part == "text")
        .map(|(_, row)| row.room.clone())
        .collect();
    let text = edited.text.as_ref();
    ledger
        .queue_edits(&source, &revision, |part, row| {
            if shows_edit(row, &edited) {
                return None;
            }
            match part {
                "text" => text.map(as_text),
                // apart from its caption: edited only when the file is another
                "media" if apart.contains(&row.room) => media
                    .as_ref()
                    .filter(|media| !row.file.as_ref().is_some_and(|f| f.holds(&media.bytes)))
                    .map(|media| media.with_caption(None)),
                "media" => media.as_ref().map(|media| media.with_caption(text)),
                _ => None,
            }
        })
        .await
}

/// Take away what was mirrored of the Telegram messages `ids` (deleted in the channel), when
/// edits are followed: a message not posted yet is never posted, the others are redacted
/// through the outbox. How many messages go.
async fn follow_deletion(ledger: &Mirrored, ids: &[i32], mirroring: Mirroring) -> Result<usize> {
    if !mirroring.follow_edits {
        return Ok(0);
    }
    let mut removed = 0;
    for id in ids {
        removed += ledger.queue_removal(&source(*id), None).await?;
    }
    Ok(removed)
}

/// An edit of a message in the channel ([`follow_edit`]): one Telegram shows as edited (not one
/// it marks as hidden, nor a change without an edit date), of a message mirrored already (a
/// newer one is posted as it is now).
async fn edit_message(
    tg: &TgClient,
    ledger: &Mirrored,
    msg: &TgMessage,
    last_forwarded: i32,
    mirroring: Mirroring,
    versions: &Versions,
) {
    if msg.edit_hide() || is_new_message(msg.id(), last_forwarded) {
        return;
    }
    let Some(at) = msg.edit_date() else {
        return;
    };
    let msg_id = msg.id();
    let edited = Edited {
        id: msg_id,
        at: at.timestamp(),
        text: format_message(msg.text(), msg.fmt_entities()),
        shown: versions.of(msg_id),
    };
    let media = msg.media();
    let download = || async {
        match &media {
            Some(media) => download_media(tg, media, msg_id).await,
            None => None,
        }
    };
    match follow_edit(ledger, edited, mirroring, download).await {
        Ok(0) => {}
        Ok(edits) => info!(
            tg_msg_id = msg_id,
            edits,
            direction = "telegram->matrix",
            "Following an edit"
        ),
        Err(e) => error!(
            tg_msg_id = msg_id,
            "telegram->matrix: could not keep an edit to send: {e:#}"
        ),
    }
}

/// Messages deleted in the channel ([`follow_deletion`]).
async fn delete_messages(ledger: &Mirrored, ids: &[i32], mirroring: Mirroring) {
    match follow_deletion(ledger, ids, mirroring).await {
        Ok(0) => {}
        Ok(removed) => info!(
            removed,
            direction = "telegram->matrix",
            "Following a deletion"
        ),
        Err(e) => error!("telegram->matrix: could not keep a deletion to send: {e:#}"),
    }
}

/// Post what the outbox holds, for as long as the bot runs.
async fn deliver_forever(outbox: Outbox<JsonStore>, client: Client) {
    let posts = report("matrix posts");
    loop {
        match outbox.deliver(&client).await {
            Ok(round) => {
                if !round.sent.is_empty() {
                    posts.ok();
                }
                for row in &round.failed {
                    error!(
                        room_id = %row.room,
                        part = %row.key,
                        direction = "telegram->matrix",
                        "Giving up, message part lost in this room: {}",
                        row.last_error.as_deref().unwrap_or("unknown")
                    );
                    posts.failed(format!(
                        "a message part was given up: {}",
                        row.last_error.as_deref().unwrap_or("unknown")
                    ));
                }
                if let Some(reason) = round.error {
                    warn!(
                        waiting = round.waiting,
                        "telegram->matrix: parts wait: {reason}"
                    );
                    posts.unavailable(format!("{} part(s) wait: {reason}", round.waiting));
                }
            }
            Err(e) => {
                error!("telegram->matrix: the outbox could not be read: {e:#}");
                posts.failed(format!("reading the outbox failed: {e:#}"));
            }
        }
        outbox.wait(OUTBOX_CHECK).await;
    }
}

// ── Main ──────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    mxbot_common::health::check_if_asked();
    mxbot_common::logging::init("telegram_mirror_bot");

    let config: Config =
        mxbot_common::config::load_toml(&mxbot_common::config::config_path_from_args())?;

    let store_path = mxbot_common::config::store_path_from_env();
    fs::create_dir_all(&store_path).await?;

    // Liveness: mxbot-common's heartbeat file (MXBOT_HEARTBEAT_FILE), refreshed by every
    // successful Matrix sync (Bot::run below), so a dead sync or a wedged runtime
    // both make the health check fail. The Telegram side ticks while it listens, so one stuck
    // reconnecting or hanging stops the heartbeat too (supervise_ticking below).

    // ── Telegram client ───────────────────────────────────────────────────────

    let session_path = store_path.join("telegram.session");
    let session = Arc::new(
        SqliteSession::open(&session_path)
            .await
            .with_context(|| format!("Failed to open Telegram session at {session_path:?}"))?,
    );

    let (tg, updates) = spawn_sender_pool(&session, config.telegram.api_id);

    if !tg.is_authorized().await? {
        info!("Not signed in: starting interactive login");
        let token = tg
            .request_login_code(&config.telegram.phone, &config.telegram.api_hash)
            .await
            .context("request_login_code failed")?;

        let code = prompt("Enter the Telegram login code: ");
        match tg.sign_in(&token, &code).await {
            Ok(_) => info!("Signed in"),
            Err(SignInError::PasswordRequired(hint)) => {
                let hint_str = hint.hint().unwrap_or("(no hint)");
                let pw = prompt(&format!("2FA password [{hint_str}]: "));
                tg.check_password(hint, &pw)
                    .await
                    .context("check_password failed")?;
                info!("Signed in with 2FA");
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        info!("Already signed in");
    }

    let last = LastId::open(store_path.join("last_message_id")).await?;
    // Parts still to post, kept across a restart (and a homeserver that is away); a file's
    // bytes wait in telegram-outbox-files until it is posted.
    let mirroring = Mirroring::from(&config.telegram);
    let outbox = Outbox::new(
        "telegram posts",
        JsonStore::open(store_path.join("telegram-outbox.json"))?,
    )
    .with_policy(outbox_policy(mirroring))
    .with_files(store_path.join("telegram-outbox-files"));
    let ledger = mirrored(&config.telegram.channel, &outbox);

    // ── Matrix client ─────────────────────────────────────────────────────────

    let matrix = Bot::builder("telegram-mirror-bot", env!("CARGO_PKG_VERSION"))
        .store_path(&store_path)
        .start(&config.matrix, &config.security)
        .await?;

    // Room messages: only the shared admin console applies here.
    inbound(&matrix).start().await?;

    // Do an initial sync so the bot knows which rooms it has joined (also
    // joins invites received while offline), then spawn continuous sync.
    info!("Performing initial Matrix sync...");
    matrix.initial_sync().await;
    info!("Initial sync complete");
    // A part a stop interrupted goes again, with its transaction ID (posted once).
    outbox.reconcile().await?;
    supervise(
        "matrix outbox",
        deliver_forever(outbox.clone(), matrix.client.clone()),
    );

    // ── Run Telegram update loop and Matrix sync concurrently ─────────────────
    //
    // Both sides are supervised: a transient failure on either one is retried
    // with backoff in place, and neither side's failure takes the other down.
    // The whole process only exits on a genuinely unrecoverable error (the
    // Telegram side's end exits through supervise_ticking), on a token the
    // homeserver rejects, or on SIGTERM/SIGINT for a clean shutdown.

    let matrix_side = matrix.clone();
    supervise_ticking("telegram updates", TELEGRAM_ALIVE_WITHIN, |alive| {
        run_telegram_bridge(
            session,
            config.telegram.api_id,
            config.telegram.channel.clone(),
            config.telegram.history_limit,
            mirroring,
            tg,
            updates,
            matrix,
            ledger,
            last,
            alive,
        )
    });

    run_matrix(matrix_side).await
}

/// The Matrix sync until SIGTERM/SIGINT ([`Bot::run`]): the sync stops between two batches,
/// then a console answer under way is finished. A token the homeserver rejects ends it with
/// that as the error.
async fn run_matrix(matrix: Bot) -> Result<()> {
    matrix.run().await
}

/// Drives Telegram update ingestion forever: resolves the target channel,
/// catches up on anything missed since `last_id`, then forwards live
/// messages. Reconnects (rebuilding the whole [`SenderPool`]) whenever the
/// connection is irrecoverably lost (`InvocationError::Dropped`), honors
/// Telegram's `FLOOD_WAIT` retry_after, and backs off with jitter for other
/// transient errors. Only returns on a genuinely permanent failure (unknown
/// channel, revoked/banned session). Ticks `alive` while it waits for updates
/// and after each forwarded message, never while reconnecting.
#[allow(clippy::too_many_arguments)]
async fn run_telegram_bridge(
    session: Arc<SqliteSession>,
    api_id: i32,
    channel: String,
    history_limit: usize,
    mirroring: Mirroring,
    mut tg: TgClient,
    mut updates: mpsc::UnboundedReceiver<UpdatesLike>,
    matrix: Bot,
    ledger: Mirrored,
    last: LastId,
    alive: Alive,
) -> Result<()> {
    let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(120)).with_jitter();
    // For the status file: while listening, a round (idle or a forwarded message) every tick
    // interval; reconnects and stream errors are failed rounds (they tick once each, and a
    // run of them longer than TELEGRAM_ALIVE_WITHIN is unhealthy as before).
    alive.expect_every(TELEGRAM_TICK_INTERVAL);
    let versions = Versions::default();

    'reconnect: loop {
        let channel_peer = loop {
            match tg.resolve_username(&channel).await {
                Ok(Some(peer)) => break peer,
                Ok(None) => {
                    error!(chat = %channel, "Configured Telegram channel not found: giving up");
                    return Err(anyhow::anyhow!("Telegram channel '{channel}' not found"));
                }
                Err(InvocationError::Dropped) => {
                    let delay = backoff.next_delay();
                    warn!(chat = %channel, ?delay, "Telegram connection pool is gone while resolving channel: reconnecting");
                    alive.failed("Telegram connection lost while resolving the channel");
                    sleep(delay).await;
                    let (new_tg, new_updates) = spawn_sender_pool(&session, api_id);
                    tg = new_tg;
                    updates = new_updates;
                }
                Err(e) if is_terminal_telegram_error(&e) => {
                    error!(chat = %channel, "Unrecoverable Telegram error while resolving channel: {e}");
                    return Err(e.into());
                }
                Err(e) => {
                    let delay = backoff.next_delay();
                    warn!(chat = %channel, "Failed to resolve Telegram channel: {e} (transient), retrying in {delay:?}");
                    alive.failed(format!("resolving the Telegram channel failed: {e}"));
                    sleep(delay).await;
                }
            }
        };
        let channel_peer_id: PeerId = match &channel_peer {
            Peer::Channel(ch) => ch.id(),
            Peer::Group(g) => g.id(),
            Peer::User(u) => u.id(),
        };
        info!(chat = %channel, ?channel_peer_id, "Mirroring Telegram channel");
        backoff.reset();

        // Catch up on anything sent while we were disconnected (also covers the very first run),
        // before listening: the first live message moves the last ID past what a failed
        // catch-up left out, and those posts were never mirrored. So a failed one is tried
        // again; only after BACKFILL_TRIES the bot goes on with live updates alone (a history
        // that cannot be read must not keep the channel silent).
        retried(
            BACKFILL_TRIES,
            &mut backoff,
            || async {
                let last_id = last.get().await;
                backfill(
                    &tg,
                    &channel_peer,
                    &matrix,
                    &ledger,
                    last_id,
                    history_limit,
                    &last,
                    mirroring,
                    &versions,
                )
                .await
            },
            |e, next| {
                alive.failed(format!("backfill failed: {e}"));
                match next {
                    Some(delay) => {
                        warn!(chat = %channel, "Backfill failed: {e}, trying again in {delay:?}")
                    }
                    None => error!(
                        chat = %channel,
                        "Backfill failed {BACKFILL_TRIES} times: {e}. Going on with live updates; \
                         posts made while the bot was away may be missing"
                    ),
                }
            },
        )
        .await;
        // the delays of those tries are not the reconnect's: it starts from its first again
        backoff.reset();

        let mut update_stream = match tg
            .stream_updates(
                updates,
                UpdatesConfiguration {
                    catch_up: false,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(stream) => stream,
            Err(e) => {
                // The receiver is spent, so start over with a fresh pool.
                let delay = backoff.next_delay();
                warn!(chat = %channel, "Could not start the Telegram update stream: {e}, retrying in {delay:?}");
                alive.failed(format!("starting the Telegram update stream failed: {e}"));
                sleep(delay).await;
                let (new_tg, new_updates) = spawn_sender_pool(&session, api_id);
                tg = new_tg;
                updates = new_updates;
                continue 'reconnect;
            }
        };
        let mut last_forwarded = last.get().await;
        info!(chat = %channel, "Listening for Telegram updates");
        backoff.reset();
        let mut ticks = tokio::time::interval(TELEGRAM_TICK_INTERVAL);

        loop {
            // Tick while waiting; the same `next` future is polled throughout, never dropped.
            let next = update_stream.next();
            tokio::pin!(next);
            let update = loop {
                tokio::select! {
                    update = &mut next => break update,
                    // Listening with nothing new: a healthy round.
                    _ = ticks.tick() => alive.idle(),
                }
            };
            match update {
                Ok(Update::NewMessage(msg)) => {
                    if msg.outgoing() || msg.peer_id() != channel_peer_id {
                        continue;
                    }
                    let msg_id = msg.id();
                    // Updates queued while the backfill ran may repeat what it sent.
                    if !is_new_message(msg_id, last_forwarded) {
                        info!(chat = %channel, tg_msg_id = msg_id, "Already mirrored, skipped");
                        continue;
                    }
                    info!(
                        chat = %channel,
                        tg_msg_id = msg_id,
                        direction = "telegram->matrix",
                        "Forwarding message"
                    );
                    versions.read(&msg);
                    forward_message(&tg, &matrix, &ledger, &msg, mirroring).await;
                    last.set(msg_id).await;
                    last_forwarded = msg_id;
                    backoff.reset();
                    alive.ok();
                }
                Ok(Update::MessageEdited(msg)) => {
                    if msg.outgoing() || msg.peer_id() != channel_peer_id {
                        continue;
                    }
                    edit_message(&tg, &ledger, &msg, last_forwarded, mirroring, &versions).await;
                    alive.ok();
                }
                Ok(Update::MessageDeleted(deletion)) => {
                    // only a channel's deletion says which chat it is in
                    if deletion.channel_id().and_then(PeerId::channel) != Some(channel_peer_id) {
                        continue;
                    }
                    delete_messages(&ledger, deletion.messages(), mirroring).await;
                    alive.ok();
                }
                Ok(_) => {}
                Err(InvocationError::Dropped) => {
                    let delay = backoff.next_delay();
                    warn!(chat = %channel, ?delay, "Telegram connection pool is gone: reconnecting");
                    alive.failed("Telegram connection lost");
                    sleep(delay).await;
                    let (new_tg, new_updates) = spawn_sender_pool(&session, api_id);
                    tg = new_tg;
                    updates = new_updates;
                    continue 'reconnect;
                }
                Err(InvocationError::Rpc(rpc)) if rpc.name == "FLOOD_WAIT" => {
                    let wait = rpc.value.unwrap_or(5).clamp(1, 3600);
                    warn!(
                        chat = %channel,
                        retry_after_s = wait,
                        "Telegram rate limit (FLOOD_WAIT): honoring retry_after"
                    );
                    alive.failed(format!("Telegram rate limit, waiting {wait} s"));
                    sleep(Duration::from_secs(wait as u64)).await;
                }
                Err(e) if is_terminal_telegram_error(&e) => {
                    error!(chat = %channel, "Unrecoverable Telegram error, giving up: {e}");
                    return Err(e.into());
                }
                Err(e) => {
                    let delay = backoff.next_delay();
                    warn!(chat = %channel, "Telegram update stream error (transient): {e}, retrying in {delay:?}");
                    alive.failed(format!("Telegram update stream error: {e}"));
                    sleep(delay).await;
                }
            }
        }
    }
}

/// How often the catch-up after a (re)connect is tried before the bot listens without it.
const BACKFILL_TRIES: u32 = 5;

/// `attempt` until it succeeds, `tries` times at most, with `backoff`'s delay between two.
/// `failed` hears of each failure and the delay before the next try (none after the last).
/// Whether it succeeded.
async fn retried<F, Fut>(
    tries: u32,
    backoff: &mut Backoff,
    mut attempt: F,
    mut failed: impl FnMut(&anyhow::Error, Option<Duration>),
) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    for tried in 1..=tries {
        let Err(error) = attempt().await else {
            return true;
        };
        if tried == tries {
            failed(&error, None);
            break;
        }
        let delay = backoff.next_delay();
        failed(&error, Some(delay));
        sleep(delay).await;
    }
    false
}

/// What the bot receives: only the shared admin console, which runs in the pipeline.
fn inbound(matrix: &Bot) -> InboundBuilder {
    matrix.inbound()
}

#[cfg(test)]
mod inbound_tests;

#[cfg(test)]
mod mirror_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc_error(name: &str) -> InvocationError {
        InvocationError::Rpc(grammers_client::sender::RpcError {
            code: 400,
            name: name.to_owned(),
            value: None,
            caused_by: None,
        })
    }

    #[test]
    fn terminal_errors_are_classified_as_permanent() {
        for name in [
            "AUTH_KEY_UNREGISTERED",
            "AUTH_KEY_INVALID",
            "SESSION_REVOKED",
            "USER_DEACTIVATED",
            "USER_DEACTIVATED_BAN",
            "PHONE_NUMBER_BANNED",
        ] {
            assert!(
                is_terminal_telegram_error(&rpc_error(name)),
                "{name} should be terminal"
            );
        }
    }

    #[test]
    fn transient_errors_are_not_classified_as_permanent() {
        for name in ["FLOOD_WAIT", "TIMEOUT", "INTERNAL", "CONNECTION_NOT_INITED"] {
            assert!(
                !is_terminal_telegram_error(&rpc_error(name)),
                "{name} should not be terminal"
            );
        }
        assert!(!is_terminal_telegram_error(&InvocationError::Dropped));
        assert!(!is_terminal_telegram_error(&InvocationError::InvalidDc));
    }

    #[test]
    fn entities_to_html_handles_unicode_and_overlapping_tags() {
        // "héllo 😀!" with Bold covering the whole ASCII-adjacent word and the emoji,
        // exercising both the surrogate-pair path and plain escaping.
        let text = "h\u{e9}llo \u{1F600}!";
        let entities = vec![tl::enums::MessageEntity::Bold(
            tl::types::MessageEntityBold {
                offset: 0,
                length: "hello ".encode_utf16().count() as i32
                    + "\u{1F600}".encode_utf16().count() as i32,
            },
        )];
        let html = entities_to_html(text, &entities);
        assert!(html.starts_with("<strong>"));
        assert!(html.contains('\u{1F600}'));
        assert!(html.ends_with("</strong>!"));
    }

    #[test]
    fn entities_to_html_escapes_plain_text() {
        let html = entities_to_html("<script>&\"\n", &[]);
        assert_eq!(html, "&lt;script&gt;&amp;&quot;<br>");
    }

    fn bold(offset: i32, length: i32) -> tl::enums::MessageEntity {
        tl::enums::MessageEntity::Bold(tl::types::MessageEntityBold { offset, length })
    }

    fn italic(offset: i32, length: i32) -> tl::enums::MessageEntity {
        tl::enums::MessageEntity::Italic(tl::types::MessageEntityItalic { offset, length })
    }

    fn url(offset: i32, length: i32) -> tl::enums::MessageEntity {
        tl::enums::MessageEntity::Url(tl::types::MessageEntityUrl { offset, length })
    }

    #[test]
    fn entities_outside_the_text_do_not_panic_and_tags_stay_closed() {
        // Offsets from the network: beyond the end, negative, overflowing.
        let html = entities_to_html(
            "hi",
            &[
                url(5, 3),
                bold(-3, 4),
                italic(1, i32::MAX),
                url(i32::MAX, i32::MAX),
            ],
        );
        assert_eq!(html, "<strong>h</strong><em>i</em>");
        assert_eq!(html.matches("<a ").count(), 0, "empty links are dropped");
    }

    #[test]
    fn entity_boundaries_inside_a_surrogate_pair_keep_the_character_whole() {
        // "a😀b": the emoji is UTF-16 units 1..3; an entity cut at unit 2 widens to it.
        let html = entities_to_html("a\u{1F600}b", &[bold(2, 1), italic(0, 2)]);
        assert_eq!(html, "<em>a<strong>\u{1F600}</strong></em>b");
        assert!(!html.contains('\u{FFFD}'));
    }

    #[test]
    fn nested_entities_close_inner_first() {
        // Bold over all, italic over the end: both end at the same position.
        let html = entities_to_html("abcd", &[bold(0, 4), italic(2, 2)]);
        assert_eq!(html, "<strong>ab<em>cd</em></strong>");
        // Same start, the longer one opens first.
        let html = entities_to_html("abcd", &[italic(0, 2), bold(0, 4)]);
        assert_eq!(html, "<strong><em>ab</em>cd</strong>");
    }

    #[test]
    fn urls_and_text_are_escaped_for_attributes() {
        let text = "x\"><script>";
        let html = entities_to_html(text, &[url(0, text.encode_utf16().count() as i32)]);
        assert_eq!(
            html,
            "<a href=\"https://x&quot;&gt;&lt;script&gt;\">x&quot;&gt;&lt;script&gt;</a>"
        );
        let (_, html) = format_message("it's <b>\nnext", None).unwrap();
        assert_eq!(html, "it&#39;s &lt;b&gt;<br>next");
    }

    #[test]
    fn bare_urls_link_absolutely() {
        let html = entities_to_html("see example.com/a", &[url(4, 13)]);
        assert_eq!(
            html,
            "see <a href=\"https://example.com/a\">example.com/a</a>"
        );
        assert_eq!(link_target("http://x.y"), "http://x.y");
    }

    #[tokio::test]
    async fn last_id_is_written_atomically_and_read_back() {
        let dir = std::env::temp_dir().join(format!("tg-mirror-last-id-{}", std::process::id()));
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("last_message_id");
        let last = LastId::open(&path).await.unwrap();
        assert_eq!(last.get().await, 0);
        last.set(7).await;
        last.set(12).await;
        assert_eq!(LastId::open(&path).await.unwrap().get().await, 12);
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["last_message_id"], "no temporary file left");
        fs::remove_dir_all(&dir).await.unwrap();
    }

    /// `store/last_message_id` as the image before this one leaves it (the number, no line
    /// end): read at a start, a message at or below it is not mirrored again, the next one is,
    /// and the file says so in the same form.
    #[tokio::test]
    async fn the_last_id_the_image_before_left_is_carried_on() {
        let dir = std::env::temp_dir().join(format!("tg-mirror-carried-{}", std::process::id()));
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("last_message_id");
        std::fs::write(&path, "4711").unwrap();

        let last = LastId::open(&path).await.unwrap();
        let last_forwarded = last.get().await;
        assert_eq!(last_forwarded, 4711);
        assert!(!is_new_message(4711, last_forwarded), "not mirrored twice");
        assert!(!is_new_message(4700, last_forwarded));
        assert!(
            is_new_message(4712, last_forwarded),
            "the next one is not forgotten"
        );
        last.set(4712).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4712");

        // a restart
        let last = LastId::open(&path).await.unwrap();
        assert_eq!(last.get().await, 4712);
        assert!(!is_new_message(4712, last.get().await));
        fs::remove_dir_all(&dir).await.unwrap();
    }

    /// Rollback: the image before this one reads the file this one writes (its reader, from
    /// before `JsonFile`: the trimmed text as a number, 0 and up).
    #[tokio::test]
    async fn the_image_before_reads_the_last_id_this_one_writes() {
        fn parse_last_id_before(text: &str) -> Option<i32> {
            text.trim().parse().ok().filter(|id| *id >= 0)
        }
        let dir = std::env::temp_dir().join(format!("tg-mirror-rollback-{}", std::process::id()));
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("last_message_id");
        let last = LastId::open(&path).await.unwrap();
        for id in [1, 4712, i32::MAX] {
            last.set(id).await;
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(parse_last_id_before(&text), Some(id));
            assert_eq!(text, id.to_string(), "the same bytes as before");
        }
        fs::remove_dir_all(&dir).await.unwrap();
    }

    /// A file that is not a number, or a negative one, counts as a first run (as no file).
    #[tokio::test]
    async fn an_unreadable_last_id_counts_as_a_first_run() {
        let dir = std::env::temp_dir().join(format!("tg-mirror-unreadable-{}", std::process::id()));
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("last_message_id");
        for (content, expected) in [("42\n", 42), ("", 0), ("-1", 0), ("4x", 0)] {
            std::fs::write(&path, content).unwrap();
            let last = LastId::open(&path).await.unwrap();
            assert_eq!(last.get().await, expected, "{content:?}");
        }
        fs::remove_dir_all(&dir).await.unwrap();
    }

    #[test]
    fn already_mirrored_messages_are_not_new() {
        assert!(is_new_message(11, 10));
        assert!(!is_new_message(10, 10));
        assert!(!is_new_message(3, 10));
        assert!(is_new_message(1, 0));
    }

    #[test]
    fn media_info_matches_the_mime_type() {
        // as `send_attachment` with `info()` sent them (the same event but for `m.mentions`:
        // mxbot-common's `a_file_message_is_what_the_sdks_send_attachment_sent`)
        use mxbot_common::matrix_sdk::ruma::{events::room::MediaSource, OwnedMxcUri};
        let source = || MediaSource::Plain(OwnedMxcUri::from("mxc://example.org/m"));
        let sent = |media: PreparedMedia| {
            Message::file(Arc::new(media.attachment())).to_json(Some(source()))
        };
        let png = PreparedMedia::new("a.png".into(), mime::IMAGE_PNG, vec![1, 2, 3]);
        assert_eq!(
            sent(png),
            serde_json::json!({"msgtype": "m.image", "body": "a.png", "url": "mxc://example.org/m",
                               "info": {"mimetype": "image/png", "size": 3}, "m.mentions": {}}),
            "undecodable image: size unknown"
        );
        let ogg = PreparedMedia::new("v.ogg".into(), "audio/ogg".parse().unwrap(), vec![0; 4]);
        assert_eq!(sent(ogg)["msgtype"], "m.audio");
        let mp4 = PreparedMedia::new("c.mp4".into(), "video/mp4".parse().unwrap(), vec![0; 4]);
        assert_eq!(sent(mp4)["msgtype"], "m.video");
        let pdf = PreparedMedia::new("a.pdf".into(), mime::APPLICATION_PDF, vec![0; 10]);
        assert_eq!(
            sent(pdf),
            serde_json::json!({"msgtype": "m.file", "body": "a.pdf", "url": "mxc://example.org/m",
                               "info": {"mimetype": "application/pdf", "size": 10}, "m.mentions": {}})
        );
    }

    #[test]
    fn rendered_house_infra_config_parses() {
        // A copy of house-infra's rendered config (fake secrets), as deployed.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/house-infra-config.toml");
        let config: Config = mxbot_common::config::load_toml(std::path::Path::new(path))
            .expect("the config house-infra renders");
        config.security.validate().unwrap();
        assert_eq!(config.telegram.history_limit, 50);
    }

    #[test]
    fn edits_and_captions_are_on_unless_switched_off() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/house-infra-config.toml");
        let config: Config = mxbot_common::config::load_toml(std::path::Path::new(path)).unwrap();
        let on = Mirroring::from(&config.telegram);
        assert!(on.follow_edits && on.caption_with_media);
        let rendered = std::fs::read_to_string(path).unwrap().replace(
            "[telegram]\n",
            "[telegram]\nfollow_edits = false\ncaption_with_media = false\n",
        );
        let off = std::env::temp_dir().join(format!("tg-config-off-{}.toml", std::process::id()));
        std::fs::write(&off, rendered).unwrap();
        let config: Config = mxbot_common::config::load_toml(&off).unwrap();
        let _ = std::fs::remove_file(&off);
        let off = Mirroring::from(&config.telegram);
        assert!(!off.follow_edits && !off.caption_with_media);
    }

    #[test]
    fn format_message_returns_none_for_empty_text() {
        assert!(format_message("", None).is_none());
    }

    // serde_json as ruma re-exports it (no dependency of this crate)
    use mxbot_common::matrix_sdk::ruma::exports::serde_json;

    /// What the text part of a Telegram message sends.
    fn sent_text(text: &str, entities: &[tl::enums::MessageEntity]) -> serde_json::Value {
        let entities = entities.to_vec();
        text_message(text, Some(&entities)).unwrap().to_json(None)
    }

    #[test]
    fn what_the_text_of_a_message_sends() {
        assert_eq!(
            sent_text("Hallo <alle>\nzwei", &[]),
            serde_json::json!({"msgtype": "m.text", "body": "Hallo <alle>\nzwei",
                               "format": "org.matrix.custom.html",
                               "formatted_body": "Hallo &lt;alle&gt;<br>zwei",
                               "m.mentions": {}})
        );
        assert_eq!(
            sent_text("bold text", &[bold(0, 4)]),
            serde_json::json!({"msgtype": "m.text", "body": "bold text",
                               "format": "org.matrix.custom.html",
                               "formatted_body": "<strong>bold</strong> text",
                               "m.mentions": {}})
        );
    }

    #[test]
    fn a_messages_text_is_shown_as_it_is_and_mentions_nobody() {
        let text = "@eve:example.org **now** [click](https://evil.example) <b>x</b>";
        let sent = sent_text(text, &[]);
        assert_eq!(sent["body"], text);
        assert_eq!(
            sent["formatted_body"],
            "@eve:example.org **now** [click](https://evil.example) &lt;b&gt;x&lt;/b&gt;"
        );
        assert_eq!(sent["m.mentions"], serde_json::json!({}));
    }

    // ── The outbox ──────────────────────────────────────────────────────────

    use mxbot_common::{
        matrix_sdk::{config::RequestConfig, ruma::RoomId},
        outbox::{Policy, Store as _},
        send::Retry,
        testing::{
            wiremock::{matchers, Mock, Request, ResponseTemplate},
            MatrixMockServer,
        },
    };
    use std::sync::Mutex;

    const A: &str = "!a:example.org";
    const B: &str = "!b:example.org";
    const CHANNEL: &str = "example_channel";

    fn outbox(dir: &std::path::Path) -> Outbox<JsonStore> {
        Outbox::new(
            "telegram posts (test)",
            JsonStore::open(dir.join("telegram-outbox.json")).unwrap(),
        )
        .with_policy(Policy {
            retry: Retry::default().attempts(1),
            backoff: Duration::ZERO,
            ..Policy::default()
        })
    }

    /// Rooms A and B joined; a send into a room listed in `down` answers 503. The rooms of
    /// the sends, in order.
    async fn homeserver(
        down: Arc<Mutex<Vec<String>>>,
    ) -> (MatrixMockServer, Client, Arc<Mutex<Vec<String>>>) {
        let server = MatrixMockServer::new().await;
        let client = server
            .client_builder()
            .on_builder(|b| b.request_config(RequestConfig::new().disable_retry()))
            .build()
            .await;
        server.mock_room_state_encryption().plain().mount().await;
        for room in [A, B] {
            server
                .sync_joined_room(&client, &RoomId::parse(room).unwrap())
                .await;
        }
        let sends = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&sends);
        Mock::given(matchers::method("PUT"))
            .and(matchers::path_regex(r"/send/m\.room\.message/"))
            .respond_with(move |request: &Request| {
                let room = request.url.path().split('/').nth(5).unwrap_or_default();
                let room = room.replace("%21", "!").replace("%3A", ":");
                seen.lock().unwrap().push(room.clone());
                if down.lock().unwrap().contains(&room) {
                    ResponseTemplate::new(503)
                        .set_body_json(serde_json::json!({ "errcode": "M_UNKNOWN", "error": "x" }))
                } else {
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "event_id": "$posted" }))
                }
            })
            .mount(server.server())
            .await;
        (server, client, sends)
    }

    fn rooms() -> Vec<OwnedRoomId> {
        [A, B].map(|r| RoomId::parse(r).unwrap()).to_vec()
    }

    #[tokio::test]
    async fn a_post_that_failed_in_one_room_is_retried_there_only() {
        let dir = std::env::temp_dir().join(format!("tg-outbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let down = Arc::new(Mutex::new(vec![B.to_owned()]));
        let (_server, client, sends) = homeserver(Arc::clone(&down)).await;
        let outbox = outbox(&dir);
        let text = text_message("hello", None).unwrap();
        for row in message_rows(&mirrored(CHANNEL, &outbox), 7, None, Some(&text), &rooms()) {
            outbox.enqueue(row).await.unwrap();
        }
        let round = outbox.deliver(&client).await.unwrap();
        assert_eq!(round.sent.len(), 1);
        assert_eq!(round.waiting, 1);
        down.lock().unwrap().clear();
        let round = outbox.deliver(&client).await.unwrap();
        assert_eq!(round.sent.len(), 1);
        assert_eq!(round.sent[0].0.room.as_str(), B);
        assert_eq!(*sends.lock().unwrap(), [A, B, B], "A once, B again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_message_queued_again_after_a_restart_posts_nothing_twice() {
        let dir = std::env::temp_dir().join(format!("tg-outbox-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (_server, client, sends) = homeserver(Arc::default()).await;
        let text = text_message("hello", None).unwrap();
        let first = outbox(&dir);
        for row in message_rows(&mirrored(CHANNEL, &first), 7, None, Some(&text), &rooms()) {
            assert!(first.enqueue(row).await.unwrap());
        }
        first.deliver(&client).await.unwrap();
        drop(first);
        // the stop came before last_message_id was written: the backfill forwards 7 again
        let again = outbox(&dir);
        again.reconcile().await.unwrap();
        for row in message_rows(&mirrored(CHANNEL, &again), 7, None, Some(&text), &rooms()) {
            assert!(!again.enqueue(row).await.unwrap());
        }
        assert!(again.deliver(&client).await.unwrap().sent.is_empty());
        assert_eq!(sends.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The rows of Telegram message `msg_id` queued as `forward_message` queues them: whether
    /// each was new.
    async fn queue(
        outbox: &Outbox<JsonStore>,
        msg_id: i32,
        media: Option<&Message>,
        text: Option<&Message>,
    ) -> Vec<bool> {
        let mut new = Vec::new();
        for row in message_rows(&mirrored(CHANNEL, outbox), msg_id, media, text, &rooms()) {
            new.push(outbox.enqueue(row).await.unwrap());
        }
        new
    }

    /// The sends the homeserver received: (room, transaction ID, body).
    async fn sends_of(server: &MatrixMockServer) -> Vec<(String, String, String)> {
        server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.method.as_str() == "PUT" && r.url.path().contains("/send/"))
            .map(|r| {
                let parts: Vec<&str> = r.url.path().split('/').collect();
                let room = parts[5].replace("%21", "!").replace("%3A", ":");
                let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                (
                    room,
                    parts
                        .last()
                        .unwrap()
                        .replace("%21", "!")
                        .replace("%3A", ":"),
                    body["body"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn messages_the_image_before_queued_are_not_posted_again_after_an_update() {
        let dir = std::env::temp_dir().join(format!("tg-outbox-before-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (server, client, _) = homeserver(Arc::default()).await;
        let (seven, eight, nine) = (
            text_message("seven", None).unwrap(),
            text_message("eight", None).unwrap(),
            text_message("nine", None).unwrap(),
        );
        // the outbox as the image before leaves it: message 7 posted in both rooms, message 8
        // queued (its rows keyed and with a transaction ID of their own), last_message_id 6
        {
            let before = outbox(&dir);
            for (id, message) in [(7, &seven), (8, &eight)] {
                for room in [A, B] {
                    let room = RoomId::parse(room).unwrap();
                    let row = Outgoing::new(format!("tg:{id}:text:{room}"), &room, message)
                        .send_key(&mxbot_common::send::SendKey::stored(format!(
                            "old-{id}-{room}"
                        )));
                    before.enqueue(row).await.unwrap();
                }
            }
            let store = before.store();
            for mut row in store.rows(&[mxbot_common::outbox::State::Pending]).unwrap() {
                if row.key.starts_with("tg:7:") {
                    row.state = mxbot_common::outbox::State::Sent;
                    row.event_id = Some("$old-7".try_into().unwrap());
                    row.done_at = Some(1);
                    row.content = None;
                    store.update(&row).unwrap();
                }
            }
        }
        // after the update the backfill forwards 7, 8 and 9
        let after = outbox(&dir);
        after.reconcile().await.unwrap();
        assert_eq!(queue(&after, 7, None, Some(&seven)).await, [false, false]);
        assert_eq!(queue(&after, 8, None, Some(&eight)).await, [false, false]);
        assert_eq!(queue(&after, 9, None, Some(&nine)).await, [true, true]);
        after.deliver(&client).await.unwrap();
        let sends = sends_of(&server).await;
        let described: Vec<(&str, &str)> = sends
            .iter()
            .map(|(room, _, body)| (room.as_str(), body.as_str()))
            .collect();
        assert_eq!(
            described,
            [(A, "eight"), (A, "nine"), (B, "eight"), (B, "nine")]
        );
        // message 8 with the transaction IDs it was queued with
        assert_eq!(sends[0].1, format!("old-8-{A}"));
        assert_eq!(sends[2].1, format!("old-8-{B}"));
        assert!(after.deliver(&client).await.unwrap().sent.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_message_goes_with_one_transaction_id_and_the_ledger_finds_where_it_went() {
        let dir = std::env::temp_dir().join(format!("tg-outbox-ledger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (server, client, _) = homeserver(Arc::default()).await;
        let text = text_message("hello", None).unwrap();
        let first = outbox(&dir);
        queue(&first, 9, None, Some(&text)).await;
        first.deliver(&client).await.unwrap();
        // the outbox lost (a fresh store): queued again, it goes with the same transaction IDs,
        // and the homeserver answers with the events it made then
        std::fs::remove_dir_all(&dir).unwrap();
        let fresh = outbox(&dir);
        queue(&fresh, 9, None, Some(&text)).await;
        fresh.deliver(&client).await.unwrap();
        let txns: Vec<String> = sends_of(&server).await.into_iter().map(|s| s.1).collect();
        let ledger = mirrored(CHANNEL, &fresh);
        let expected: Vec<String> = [A, A, B, B]
            .iter()
            .map(|room| {
                ledger
                    .send_key("tg:9", "text")
                    .txn_in(&RoomId::parse(room).unwrap())
                    .to_string()
            })
            .collect();
        let mut sorted = txns.clone();
        sorted.sort();
        let mut expected_sorted = expected.clone();
        expected_sorted.sort();
        assert_eq!(sorted, expected_sorted);
        // another channel's message 9 is another message
        assert_ne!(
            mirrored("another_channel", &fresh)
                .send_key("tg:9", "text")
                .txn_in(&RoomId::parse(A).unwrap()),
            ledger
                .send_key("tg:9", "text")
                .txn_in(&RoomId::parse(A).unwrap())
        );
        // where it went, as an edit or a deletion on Telegram would need it
        let entries: Vec<(String, String)> = ledger
            .entries("tg:9")
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.room.to_string(), e.part))
            .collect();
        assert_eq!(
            entries,
            [
                (A.to_owned(), "text".to_owned()),
                (B.to_owned(), "text".to_owned())
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The contents the homeserver received, in order: (room, content).
    async fn contents_of(server: &MatrixMockServer) -> Vec<(String, serde_json::Value)> {
        server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.method.as_str() == "PUT" && r.url.path().contains("/send/"))
            .map(|r| {
                let room = r.url.path().split('/').nth(5).unwrap_or_default();
                (
                    room.replace("%21", "!").replace("%3A", ":"),
                    serde_json::from_slice(&r.body).unwrap(),
                )
            })
            .collect()
    }

    /// Uploads answered with `mxc://example.org/upload`.
    async fn accept_uploads(server: &MatrixMockServer) {
        server
            .mock_authenticated_media_config()
            .ok_default()
            .mount()
            .await;
        server
            .mock_upload()
            .ok(mxbot_common::matrix_sdk::ruma::mxc_uri!(
                "mxc://example.org/upload"
            ))
            .mount()
            .await;
    }

    fn picture() -> PreparedMedia {
        PreparedMedia::new("photo.jpg".into(), mime::IMAGE_JPEG, vec![0xff, 0xd8, 1, 2])
    }

    /// Switched off (`caption_with_media = false`), as before.
    #[tokio::test]
    async fn a_picture_and_its_caption_are_two_events_in_each_room_when_switched_off() {
        let dir = std::env::temp_dir().join(format!("tg-outbox-caption-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (server, client, _) = homeserver(Arc::default()).await;
        accept_uploads(&server).await;
        let outbox = outbox(&dir).with_files(dir.join("files"));
        let text = format_message("Look", Some(&vec![bold(0, 4)]));
        let (media, caption) = post_parts(Some(&picture()), text.as_ref(), false);
        queue(&outbox, 3, media.as_ref(), caption.as_ref()).await;
        outbox.deliver(&client).await.unwrap();
        let sent = contents_of(&server).await;
        let described: Vec<(&str, &str, &str)> = sent
            .iter()
            .map(|(room, c)| {
                (
                    room.as_str(),
                    c["msgtype"].as_str().unwrap(),
                    c["body"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            described,
            [
                (A, "m.image", "photo.jpg"),
                (A, "m.text", "Look"),
                (B, "m.image", "photo.jpg"),
                (B, "m.text", "Look")
            ]
        );
        assert_eq!(sent[0].1["url"], "mxc://example.org/upload");
        assert!(sent[0].1.get("filename").is_none());
        assert_eq!(sent[1].1["formatted_body"], "<strong>Look</strong>");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_message_is_media_then_text_in_each_room() {
        let text = text_message("caption", None).unwrap();
        let media = Message::plain("a picture");
        let dir = std::env::temp_dir().join(format!("tg-outbox-keys-{}", std::process::id()));
        let outbox = outbox(&dir);
        let keys: Vec<String> = message_rows(
            &mirrored(CHANNEL, &outbox),
            3,
            Some(&media),
            Some(&text),
            &rooms(),
        )
        .iter()
        .map(|row| row.key().to_owned())
        .collect();
        assert_eq!(
            keys,
            [
                "tg:3:media:!a:example.org",
                "tg:3:text:!a:example.org",
                "tg:3:media:!b:example.org",
                "tg:3:text:!b:example.org"
            ]
        );
    }
}
