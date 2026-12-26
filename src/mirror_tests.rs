//! Edits and deletions on Telegram followed in the Matrix rooms, and a file with its caption as
//! one event, against the mock homeserver. Telegram itself is not here: the bot's side of an
//! update (`follow_edit`, `follow_deletion`) is called with what the update says.

use super::*;
use mxbot_common::matrix_sdk::ruma::exports::serde_json;
use mxbot_common::{
    matrix_sdk::ruma::{mxc_uri, RoomId, TransactionId},
    send::Retry,
    testing::{
        security,
        wiremock::{matchers, Match, Mock, Request, ResponseTemplate},
        Homeserver, Sent,
    },
};
use std::sync::atomic::{AtomicBool, Ordering};

const A: &str = "!a:example.org";
const B: &str = "!b:example.org";
const CHANNEL: &str = "example_channel";

const ON: Mirroring = Mirroring {
    follow_edits: true,
    caption_with_media: true,
};
const OFF: Mirroring = Mirroring {
    follow_edits: false,
    caption_with_media: false,
};

fn room(id: &str) -> &RoomId {
    <&RoomId>::try_from(id).unwrap()
}

/// The bot in rooms A and B; every send and redaction answered (`$sent-1`, …) unless the
/// homeserver is away (503); uploads answered with `mxc://example.org/upload`.
struct Mirror {
    server: Homeserver,
    bot: Bot,
    away: Away,
    dir: PathBuf,
}

/// Whether the homeserver is away: a matcher for its 503.
#[derive(Clone, Default)]
struct Away(Arc<AtomicBool>);

impl Away {
    fn set(&self, away: bool) {
        self.0.store(away, Ordering::SeqCst);
    }
}

impl Match for Away {
    fn matches(&self, _request: &Request) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn mirror() -> Mirror {
    let server = Homeserver::new().await;
    let dir = std::env::temp_dir().join(format!("mirror-edits-{}", TransactionId::new()));
    let bot = server
        .start_bot(&dir.join("matrix"), &security(""))
        .await
        .unwrap();
    server.join(&bot, room(A)).await;
    server.join(&bot, room(B)).await;
    let away = Away::default();
    Mock::given(matchers::method("PUT"))
        .and(matchers::path_regex(r"/(send|redact)/"))
        .and(away.clone())
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_json(serde_json::json!({"errcode": "M_UNKNOWN", "error": "restarting"})),
        )
        .with_priority(1)
        .mount(server.server().server())
        .await;
    server.accept_sends().await;
    server
        .server()
        .mock_authenticated_media_config()
        .ok_default()
        .mount()
        .await;
    server
        .server()
        .mock_upload()
        .ok(mxc_uri!("mxc://example.org/upload"))
        .mount()
        .await;
    Mirror {
        server,
        bot,
        away,
        dir,
    }
}

impl Mirror {
    /// The bot's outbox as `main` opens it (a restart: opened again), one try per round, no
    /// pause.
    async fn outbox(&self, mirroring: Mirroring) -> Outbox<JsonStore> {
        let outbox = Outbox::new(
            "telegram posts (test)",
            JsonStore::open(self.dir.join("telegram-outbox.json")).unwrap(),
        )
        .with_policy(Policy {
            retry: Retry::default().attempts(1),
            backoff: Duration::ZERO,
            room_wait: Duration::ZERO,
            ..outbox_policy(mirroring)
        })
        .with_files(self.dir.join("telegram-outbox-files"));
        outbox.reconcile().await.unwrap();
        outbox
    }

    /// Message `id` queued as `forward_message` queues it, into A and B.
    async fn post(
        &self,
        outbox: &Outbox<JsonStore>,
        id: i32,
        media: Option<&PreparedMedia>,
        text: Option<&str>,
        mirroring: Mirroring,
    ) {
        let text = text.and_then(|t| format_message(t, None));
        let (media, text) = post_parts(media, text.as_ref(), mirroring.caption_with_media);
        let rooms = [A, B].map(|r| room(r).to_owned());
        for row in message_rows(
            &mirrored(CHANNEL, outbox),
            id,
            media.as_ref(),
            text.as_ref(),
            &rooms,
        ) {
            outbox.enqueue(row).await.unwrap();
        }
    }

    async fn deliver(&self, outbox: &Outbox<JsonStore>) -> mxbot_common::outbox::Round {
        outbox.deliver(&self.bot.client).await.unwrap()
    }

    async fn sent(&self) -> Vec<Sent> {
        self.server.sent().await
    }

    /// The bytes of each upload, in order.
    async fn uploads(&self) -> Vec<Vec<u8>> {
        self.server
            .server()
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path().contains("/media/"))
            .map(|r| r.body)
            .collect()
    }
}

/// An edit of message `id` at `at` (Unix seconds) to `text`.
fn edited(id: i32, at: i64, text: Option<&str>) -> Edited {
    Edited {
        id,
        at,
        text: text.and_then(|t| format_message(t, None)),
        shown: None,
    }
}

/// A Unix time well after anything the tests queue.
fn later() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 60
}

fn picture(bytes: &[u8]) -> PreparedMedia {
    PreparedMedia::new("photo.jpg".into(), mime::IMAGE_JPEG, bytes.to_vec())
}

/// A download that must not happen.
async fn no_download() -> Option<PreparedMedia> {
    panic!("nothing to download for this edit")
}

/// (room, what it is, the event it is about) of each send.
fn described(sent: &[Sent]) -> Vec<(String, String, String)> {
    sent.iter()
        .map(|s| {
            let what = match (s.event_type.as_str(), s.rel_type()) {
                ("m.room.redaction", _) => "redaction".to_owned(),
                (_, Some("m.replace")) => format!(
                    "edit to {}",
                    s.content["m.new_content"]["body"]
                        .as_str()
                        .unwrap_or_default()
                ),
                _ => format!(
                    "{} {}",
                    s.content["msgtype"].as_str().unwrap_or("?"),
                    s.body()
                ),
            };
            let about = s.redacts().or(s.relates_to()).unwrap_or_default();
            (s.room.to_string(), what, about.to_owned())
        })
        .collect()
}

fn row(room: &str, what: &str, about: &str) -> (String, String, String) {
    (room.to_owned(), what.to_owned(), about.to_owned())
}

#[tokio::test]
async fn a_picture_and_its_caption_are_one_event_in_each_room() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    let caption = format_message(
        "Look",
        Some(&vec![tl::enums::MessageEntity::Bold(
            tl::types::MessageEntityBold {
                offset: 0,
                length: 4,
            },
        )]),
    );
    let (media, text) = post_parts(Some(&picture(b"jpeg")), caption.as_ref(), true);
    assert!(text.is_none());
    let rooms = [A, B].map(|r| room(r).to_owned());
    for row in message_rows(&mirrored(CHANNEL, &outbox), 3, media.as_ref(), None, &rooms) {
        outbox.enqueue(row).await.unwrap();
    }
    m.deliver(&outbox).await;
    let sent = m.sent().await;
    assert_eq!(sent.len(), 2, "one event per room");
    for (s, at) in sent.iter().zip([A, B]) {
        assert_eq!(s.room, at);
        assert_eq!(
            s.content,
            serde_json::json!({
                "msgtype": "m.image",
                "body": "Look",
                "format": "org.matrix.custom.html",
                "formatted_body": "<strong>Look</strong>",
                "filename": "photo.jpg",
                "url": "mxc://example.org/upload",
                "info": { "mimetype": "image/jpeg", "size": 4 },
                "m.mentions": {}
            })
        );
    }
    // a file without a caption and a text without a file are as before
    let (media, text) = post_parts(Some(&picture(b"jpeg")), None, true);
    assert_eq!(
        media.unwrap().to_json(None)["body"],
        "photo.jpg",
        "the file name"
    );
    assert!(text.is_none());
    let hello = format_message("hello", None);
    let (media, text) = post_parts(None, hello.as_ref(), true);
    assert!(media.is_none());
    assert_eq!(text.unwrap().to_json(None)["msgtype"], "m.text");
}

#[tokio::test]
async fn a_text_corrected_while_its_file_was_still_downloading_is_followed() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    let ledger = mirrored(CHANNEL, &outbox);
    // posted two minutes ago and corrected 20 s later, while its file was downloading: the bot
    // queues what it read at first only now, later than the edit, with the old text
    let posted = later() - 180;
    let versions = Versions::default();
    versions.note(7, posted);
    m.post(&outbox, 7, None, Some("sevn"), ON).await;
    m.deliver(&outbox).await;
    let corrected = Edited {
        shown: versions.of(7),
        ..edited(7, posted + 20, Some("seven"))
    };
    let queued = follow_edit(&ledger, corrected, ON, no_download)
        .await
        .unwrap();
    assert_eq!(queued, 2, "the old text is in both rooms: both are edited");
    m.deliver(&outbox).await;
    assert_eq!(
        described(&m.sent().await[2..]),
        [
            row(A, "edit to seven", "$sent-1"),
            row(B, "edit to seven", "$sent-2"),
        ]
    );

    // read from the history after its edit (a catch-up): it shows the edit already, and so
    // does a message this run knows no version of (a restart since) that was queued after it
    versions.note(8, posted + 20);
    m.post(&outbox, 8, None, Some("eight"), ON).await;
    m.post(&outbox, 9, None, Some("nine"), ON).await;
    m.deliver(&outbox).await;
    for id in [8, 9] {
        let again = Edited {
            shown: versions.of(id),
            ..edited(id, posted + 20, Some("the same"))
        };
        assert_eq!(
            follow_edit(&ledger, again, ON, no_download).await.unwrap(),
            0
        );
    }
}

#[test]
fn the_versions_of_the_newest_messages_are_kept() {
    let versions = Versions::default();
    for id in 1..=(VERSIONS_KEPT as i32 + 2) {
        versions.note(id, i64::from(id) * 10);
    }
    assert_eq!((versions.of(1), versions.of(2)), (None, None));
    assert_eq!(versions.of(3), Some(30));
    // forwarded again as it is after an edit: the newer version counts
    versions.note(3, 31);
    assert_eq!(versions.of(3), Some(31));
}

#[tokio::test(start_paused = true)]
async fn a_failed_catch_up_is_tried_again_before_the_bot_listens() {
    let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(120));
    let mut calls = 0;
    let mut heard = Vec::new();
    let caught_up = retried(
        5,
        &mut backoff,
        || {
            calls += 1;
            let fails = calls < 3;
            async move {
                match fails {
                    true => Err(anyhow::anyhow!("history not read")),
                    false => Ok(()),
                }
            }
        },
        |_, next| heard.push(next.is_some()),
    )
    .await;
    assert!(caught_up);
    assert_eq!((calls, heard), (3, vec![true, true]));

    // a history that cannot be read at all: given up after its tries, and said so once
    let (mut calls, mut heard) = (0, Vec::new());
    let caught_up = retried(
        3,
        &mut backoff,
        || {
            calls += 1;
            async { Err(anyhow::anyhow!("history not read")) }
        },
        |_, next| heard.push(next.is_some()),
    )
    .await;
    assert!(!caught_up);
    assert_eq!((calls, heard), (3, vec![true, true, false]));
}

#[tokio::test]
async fn an_edit_on_telegram_edits_each_mirrored_message_quietly_and_once() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    m.post(&outbox, 7, None, Some("seven"), ON).await;
    m.deliver(&outbox).await;
    let ledger = mirrored(CHANNEL, &outbox);
    let at = later();
    let queued = follow_edit(
        &ledger,
        edited(7, at, Some("seven <fixed>")),
        ON,
        no_download,
    )
    .await
    .unwrap();
    assert_eq!(queued, 2);
    m.deliver(&outbox).await;
    let sent = m.sent().await;
    assert_eq!(
        described(&sent),
        [
            row(A, "m.text seven", ""),
            row(B, "m.text seven", ""),
            row(A, "edit to seven <fixed>", "$sent-1"),
            row(B, "edit to seven <fixed>", "$sent-2"),
        ]
    );
    let edit = &sent[2].content;
    assert_eq!(edit["body"], "* seven <fixed>");
    assert_eq!(
        edit["m.new_content"]["formatted_body"],
        "seven &lt;fixed&gt;"
    );
    assert_eq!(edit["m.mentions"], serde_json::json!({}), "it rings nobody");
    assert_eq!(edit["m.new_content"]["m.mentions"], serde_json::json!({}));

    // Telegram says it again (another update of the same edit), also after a restart: no
    // second edit
    assert_eq!(
        follow_edit(
            &ledger,
            edited(7, at, Some("seven <fixed>")),
            ON,
            no_download
        )
        .await
        .unwrap(),
        0
    );
    drop((outbox, ledger));
    let outbox = m.outbox(ON).await;
    let ledger = mirrored(CHANNEL, &outbox);
    assert_eq!(
        follow_edit(
            &ledger,
            edited(7, at, Some("seven <fixed>")),
            ON,
            no_download
        )
        .await
        .unwrap(),
        0
    );
    m.deliver(&outbox).await;
    assert_eq!(m.sent().await.len(), 4);

    // a second edit is another edit
    follow_edit(&ledger, edited(7, at + 5, Some("seven!")), ON, no_download)
        .await
        .unwrap();
    m.deliver(&outbox).await;
    assert_eq!(
        described(&m.sent().await[4..]),
        [
            row(A, "edit to seven!", "$sent-1"),
            row(B, "edit to seven!", "$sent-2")
        ]
    );
}

#[tokio::test]
async fn an_edit_of_a_message_the_bot_does_not_know_does_nothing() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    let ledger = mirrored(CHANNEL, &outbox);
    // never mirrored, or forgotten (older than the outbox keeps sent rows)
    assert_eq!(
        follow_edit(&ledger, edited(41, later(), Some("x")), ON, no_download)
            .await
            .unwrap(),
        0
    );
    // mirrored after it was edited (a backfill): it shows that version already
    m.post(&outbox, 8, None, Some("eight, edited"), ON).await;
    m.deliver(&outbox).await;
    assert_eq!(
        follow_edit(
            &ledger,
            edited(8, later() - 3600, Some("eight, edited")),
            ON,
            no_download
        )
        .await
        .unwrap(),
        0
    );
    m.deliver(&outbox).await;
    assert_eq!(m.sent().await.len(), 2, "the two posts only");
    assert!(outbox.rows().await.unwrap().iter().all(|r| r.of.is_none()));
}

#[tokio::test]
async fn an_edit_while_the_homeserver_is_away_goes_once_it_is_back() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    m.post(&outbox, 7, None, Some("seven"), ON).await;
    m.deliver(&outbox).await;
    let ledger = mirrored(CHANNEL, &outbox);
    m.away.set(true);
    follow_edit(
        &ledger,
        edited(7, later(), Some("seven, fixed")),
        ON,
        no_download,
    )
    .await
    .unwrap();
    for _ in 0..3 {
        let round = m.deliver(&outbox).await;
        assert_eq!(round.waiting, 2);
        assert!(round.failed.is_empty());
    }
    m.away.set(false);
    m.deliver(&outbox).await;
    // tried while away (each time with its transaction ID), then out: one edit per room
    let mut edits: Vec<_> = described(&m.sent().await)
        .into_iter()
        .filter(|(_, what, _)| what.starts_with("edit"))
        .collect();
    assert_eq!(edits.len(), 2 * 4, "three tries while away, one after");
    edits.sort();
    edits.dedup();
    assert_eq!(
        edits,
        [
            row(A, "edit to seven, fixed", "$sent-1"),
            row(B, "edit to seven, fixed", "$sent-2"),
        ]
    );
    let txns: std::collections::HashSet<String> = m
        .server
        .requests_to("/send/m.room.message/")
        .await
        .into_iter()
        .filter(|r| {
            serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["m.relates_to"]
                ["rel_type"]
                == "m.replace"
        })
        .map(|r| r.url.path().rsplit('/').next().unwrap().to_owned())
        .collect();
    assert_eq!(
        txns.len(),
        2,
        "each edit with one transaction ID over all its tries"
    );
    assert!(outbox
        .rows()
        .await
        .unwrap()
        .iter()
        .all(|r| !r.state.is_open()));
    m.deliver(&outbox).await;
    assert_eq!(m.sent().await.len(), 2 + 8, "nothing more");
}

#[tokio::test]
async fn a_restart_between_the_telegram_update_and_the_matrix_edit_loses_nothing() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    m.post(&outbox, 7, None, Some("seven"), ON).await;
    m.deliver(&outbox).await;
    let at = later();
    m.away.set(true);
    follow_edit(
        &mirrored(CHANNEL, &outbox),
        edited(7, at, Some("seven, fixed")),
        ON,
        no_download,
    )
    .await
    .unwrap();
    // the bot stops before the edit is out
    drop(outbox);
    m.away.set(false);
    let outbox = m.outbox(ON).await;
    // after the restart the backfill finds the message edited: nothing more is queued
    assert_eq!(
        follow_edit(
            &mirrored(CHANNEL, &outbox),
            edited(7, at, Some("seven, fixed")),
            ON,
            no_download
        )
        .await
        .unwrap(),
        0
    );
    m.deliver(&outbox).await;
    assert_eq!(
        described(&m.sent().await),
        [
            row(A, "m.text seven", ""),
            row(B, "m.text seven", ""),
            row(A, "edit to seven, fixed", "$sent-1"),
            row(B, "edit to seven, fixed", "$sent-2"),
        ]
    );
    // with the ledger's transaction IDs: the same edit queued anew is the same event
    let ledger = mirrored(CHANNEL, &outbox);
    let rows = outbox.rows().await.unwrap();
    let edit = rows.iter().find(|r| r.of.is_some() && r.room == A).unwrap();
    assert_eq!(
        edit.txn,
        ledger
            .send_key("tg:7", &format!("text/edit/{at}"))
            .txn_in(room(A))
    );
}

#[tokio::test]
async fn switched_off_edits_and_deletions_are_not_followed_and_sent_rows_kept_as_before() {
    let m = mirror().await;
    let outbox = m.outbox(OFF).await;
    m.post(&outbox, 7, None, Some("seven"), OFF).await;
    m.deliver(&outbox).await;
    let ledger = mirrored(CHANNEL, &outbox);
    assert_eq!(
        follow_edit(&ledger, edited(7, later(), Some("x")), OFF, no_download)
            .await
            .unwrap(),
        0
    );
    assert_eq!(follow_deletion(&ledger, &[7], OFF).await.unwrap(), 0);
    m.deliver(&outbox).await;
    assert_eq!(m.sent().await.len(), 2);
    let before = Policy::default();
    let off = outbox_policy(OFF);
    assert_eq!(
        (off.keep_sent, off.max_sent),
        (before.keep_sent, before.max_sent)
    );
    let on = outbox_policy(ON);
    assert_eq!(
        (on.keep_sent, on.max_sent),
        (Duration::from_secs(30 * 24 * 3600), 2000)
    );
}

#[tokio::test]
async fn an_edited_picture_its_caption_changed_or_the_picture_replaced() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    m.post(&outbox, 3, Some(&picture(b"jpeg-1")), Some("Look"), ON)
        .await;
    m.deliver(&outbox).await;
    let ledger = mirrored(CHANNEL, &outbox);
    let at = later();
    // only the caption changed: the picture goes with the edit again (an edit of a file
    // carries the file), with the new caption
    let same = || async { Some(picture(b"jpeg-1")) };
    follow_edit(&ledger, edited(3, at, Some("Look here")), ON, same)
        .await
        .unwrap();
    m.deliver(&outbox).await;
    // the picture replaced, the caption as it was
    let other = || async { Some(picture(b"jpeg-2")) };
    follow_edit(&ledger, edited(3, at + 1, Some("Look here")), ON, other)
        .await
        .unwrap();
    m.deliver(&outbox).await;
    let sent = m.sent().await;
    assert_eq!(
        described(&sent),
        [
            row(A, "m.image Look", ""),
            row(B, "m.image Look", ""),
            row(A, "edit to Look here", "$sent-1"),
            row(B, "edit to Look here", "$sent-2"),
            row(A, "edit to Look here", "$sent-1"),
            row(B, "edit to Look here", "$sent-2"),
        ]
    );
    for edit in &sent[2..] {
        let new = &edit.content["m.new_content"];
        assert_eq!(new["msgtype"], "m.image");
        assert_eq!(new["filename"], "photo.jpg");
        assert_eq!(new["url"], "mxc://example.org/upload");
        assert_eq!(edit.content["url"], "mxc://example.org/upload");
    }
    assert_eq!(
        m.uploads().await,
        [b"jpeg-1".to_vec(), b"jpeg-1".to_vec(), b"jpeg-2".to_vec()],
        "once per round and file"
    );
    // a download that failed: the picture's event is left as it is
    let failed = || async { None };
    assert_eq!(
        follow_edit(&ledger, edited(3, at + 2, Some("Look!")), ON, failed)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_picture_posted_apart_from_its_caption_has_each_edited_as_it_changed() {
    let m = mirror().await;
    // posted by the image before (or switched off): the picture, then the caption as text
    let outbox = m.outbox(OFF).await;
    m.post(&outbox, 3, Some(&picture(b"jpeg-1")), Some("Look"), OFF)
        .await;
    m.deliver(&outbox).await;
    drop(outbox);
    let outbox = m.outbox(ON).await;
    let ledger = mirrored(CHANNEL, &outbox);
    let at = later();
    let same = || async { Some(picture(b"jpeg-1")) };
    follow_edit(&ledger, edited(3, at, Some("Look here")), ON, same)
        .await
        .unwrap();
    m.deliver(&outbox).await;
    let other = || async { Some(picture(b"jpeg-2")) };
    follow_edit(&ledger, edited(3, at + 1, Some("Look here")), ON, other)
        .await
        .unwrap();
    m.deliver(&outbox).await;
    let sent = m.sent().await;
    assert_eq!(
        described(&sent[4..]),
        [
            // the caption changed: its text is edited, the picture is not
            row(A, "edit to Look here", "$sent-2"),
            row(B, "edit to Look here", "$sent-4"),
            // the picture replaced: it is edited (without a caption); the text again
            row(A, "edit to photo.jpg", "$sent-1"),
            row(A, "edit to Look here", "$sent-2"),
            row(B, "edit to photo.jpg", "$sent-3"),
            row(B, "edit to Look here", "$sent-4"),
        ]
    );
    assert_eq!(m.uploads().await.last().unwrap(), b"jpeg-2");
}

#[tokio::test]
async fn a_deletion_on_telegram_takes_the_mirrored_messages_away() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    m.post(&outbox, 7, None, Some("seven"), ON).await;
    m.deliver(&outbox).await;
    let ledger = mirrored(CHANNEL, &outbox);
    // 7 deleted, 9 is not the bot's
    assert_eq!(follow_deletion(&ledger, &[7, 9], ON).await.unwrap(), 2);
    assert_eq!(
        follow_deletion(&ledger, &[7], ON).await.unwrap(),
        2,
        "the same rows"
    );
    m.deliver(&outbox).await;
    assert_eq!(
        described(&m.sent().await[2..]),
        [
            row(A, "redaction", "$sent-1"),
            row(B, "redaction", "$sent-2")
        ]
    );
    m.deliver(&outbox).await;
    assert_eq!(m.sent().await.len(), 4, "once");
    // a message taken away is not edited any more
    assert_eq!(
        follow_edit(&ledger, edited(7, later(), Some("x")), ON, no_download)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_message_deleted_before_it_was_posted_is_never_posted() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    m.post(&outbox, 7, None, Some("seven"), ON).await;
    follow_edit(
        &mirrored(CHANNEL, &outbox),
        edited(7, later(), Some("seven!")),
        ON,
        no_download,
    )
    .await
    .unwrap();
    assert_eq!(
        follow_deletion(&mirrored(CHANNEL, &outbox), &[7], ON)
            .await
            .unwrap(),
        2
    );
    let round = m.deliver(&outbox).await;
    assert!(m.sent().await.is_empty());
    assert!(round.failed.is_empty());
}

#[tokio::test]
async fn a_deletion_while_the_homeserver_is_away_or_across_a_restart_goes_once_it_is_back() {
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    m.post(&outbox, 7, None, Some("seven"), ON).await;
    m.deliver(&outbox).await;
    m.away.set(true);
    // and one the server has not taken yet: tried while away, so maybe in the room
    m.post(&outbox, 8, None, Some("eight"), ON).await;
    m.deliver(&outbox).await;
    let ledger = mirrored(CHANNEL, &outbox);
    assert_eq!(follow_deletion(&ledger, &[7, 8], ON).await.unwrap(), 4);
    m.deliver(&outbox).await;
    drop((outbox, ledger));
    m.away.set(false);
    let outbox = m.outbox(ON).await;
    m.deliver(&outbox).await;
    m.deliver(&outbox).await;
    let accepted: Vec<_> = described(&m.sent().await)
        .into_iter()
        .filter(|(_, what, _)| what == "redaction")
        .collect();
    let eight: Vec<String> = mirrored(CHANNEL, &outbox)
        .entries("tg:8")
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.event.to_string())
        .collect();
    assert_eq!(eight.len(), 2, "eight went out once the server was back");
    let mut redacted: Vec<String> = accepted
        .iter()
        .filter(|(_, _, about)| about.starts_with("$sent-"))
        .map(|(_, _, about)| about.clone())
        .collect();
    redacted.sort();
    redacted.dedup();
    let mut expected = vec!["$sent-1".to_owned(), "$sent-2".to_owned()];
    expected.extend(eight);
    expected.sort();
    assert_eq!(redacted, expected);
}

/// Rollback: the image before reads the outbox file with edits and redactions waiting (its row
/// has no `of`; serde passes over it). An edit queued after its message went out is a whole
/// edit there (the image before sends it as it is); a redaction not aimed yet names no event
/// (the image before gives it up instead of taking away another message).
#[tokio::test]
async fn the_image_before_reads_the_outbox_with_edits_and_deletions_waiting() {
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct FileBefore {
        version: u32,
        next_id: u64,
        rows: Vec<RowBefore>,
    }
    // the outbox row as the image before knows it
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct RowBefore {
        id: u64,
        key: String,
        room: String,
        event_type: String,
        content: Option<serde_json::Value>,
        #[serde(default)]
        file: Option<serde_json::Value>,
        txn: String,
        state: String,
        attempts: u32,
        created_at: u64,
        next_try_at: u64,
        #[serde(default)]
        done_at: Option<u64>,
        #[serde(default)]
        event_id: Option<String>,
        #[serde(default)]
        last_error: Option<String>,
        #[serde(default)]
        meta: serde_json::Value,
        #[serde(default)]
        group: Option<String>,
        #[serde(default)]
        follow_up: bool,
        #[serde(default)]
        acked: bool,
    }
    let m = mirror().await;
    let outbox = m.outbox(ON).await;
    m.post(&outbox, 7, None, Some("seven"), ON).await;
    m.deliver(&outbox).await;
    m.away.set(true);
    m.post(&outbox, 8, None, Some("eight"), ON).await;
    m.deliver(&outbox).await;
    let ledger = mirrored(CHANNEL, &outbox);
    follow_edit(&ledger, edited(7, later(), Some("seven!")), ON, no_download)
        .await
        .unwrap();
    follow_deletion(&ledger, &[8], ON).await.unwrap();
    let raw = std::fs::read_to_string(m.dir.join("telegram-outbox.json")).unwrap();
    let before: FileBefore = serde_json::from_str(&raw).unwrap();
    assert_eq!(before.version, 1);
    let edit = before
        .rows
        .iter()
        .find(|r| r.key == format!("tg:7:text/edit/{}:{A}", later_key(&raw)))
        .unwrap();
    assert_eq!(
        edit.content.as_ref().unwrap()["m.relates_to"]["event_id"],
        "$sent-1"
    );
    let redaction = before
        .rows
        .iter()
        .find(|r| r.event_type == "m.room.redaction" && r.room == A)
        .unwrap();
    assert!(redaction.content.as_ref().unwrap().get("redacts").is_none());
}

/// The revision in the key of the edit queued in `raw`.
fn later_key(raw: &str) -> String {
    let at = raw.find("text/edit/").unwrap() + "text/edit/".len();
    raw[at..].chars().take_while(char::is_ascii_digit).collect()
}
