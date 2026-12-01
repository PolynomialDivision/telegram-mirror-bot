//! What the bot answers from Matrix (only the admin console), against the mock homeserver.

use super::*;
use mxbot_common::{
    matrix_sdk::ruma::{
        event_id, events::AnySyncTimelineEvent, serde::Raw, RoomId, TransactionId, UserId,
    },
    testing::{deliver, events, security, Homeserver},
};

const CHANNEL: &str = "!channel:example.org";
const ADMIN_DM: &str = "!admin-dm:example.org";
const ADMIN: &str = "@admin:example.org";
const ALICE: &str = "@alice:example.org";

struct Mirror {
    server: Homeserver,
    bot: Bot,
    inbound: mxbot_common::dispatch::Inbound,
    store: PathBuf,
}

impl Drop for Mirror {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.store);
    }
}

fn room(id: &str) -> &RoomId {
    <&RoomId>::try_from(id).unwrap()
}

/// The bot in its channel room and an admin's direct chat, receiving as `main` does.
async fn mirror_bot() -> Mirror {
    let server = Homeserver::new().await;
    let store = std::env::temp_dir().join(format!("mirror-inbound-{}", TransactionId::new()));
    let bot = server
        .start_bot(
            &store,
            &security(
                "admin_users = [\"@admin:example.org\"]\nallowed_rooms = \"all\"\n[admin_dm]\nrequire_encryption = false",
            ),
        )
        .await
        .unwrap();
    server.join(&bot, room(CHANNEL)).await;
    server
        .admin_dm(&bot, room(ADMIN_DM), &UserId::parse(ADMIN).unwrap())
        .await;
    server.accept_sends().await;
    let inbound = inbound(&bot).start().await.unwrap();
    Mirror {
        server,
        bot,
        inbound,
        store,
    }
}

impl Mirror {
    /// `events` in `room`, one sync, handled.
    async fn deliver(&self, room_id: &str, events: Vec<Raw<AnySyncTimelineEvent>>) {
        deliver(
            self.server.server(),
            &self.bot.client,
            &self.inbound,
            room(room_id),
            events,
        )
        .await;
    }

    /// What the bot sent, as (room, first line), in order.
    async fn sent(&self) -> Vec<(String, String)> {
        self.server
            .sent()
            .await
            .into_iter()
            .map(|sent| (sent.room.to_string(), sent.first_line().to_owned()))
            .collect()
    }
}

fn from(
    room_id: &str,
    sender: &str,
) -> mxbot_common::testing::sdk_test::event_factory::EventFactory {
    events(room(room_id), &UserId::parse(sender).unwrap())
}

#[tokio::test]
async fn only_the_console_answers() {
    let mirror = mirror_bot().await;
    let own = mirror.bot.user_id.to_string();
    mirror
        .deliver(
            CHANNEL,
            vec![
                from(CHANNEL, ALICE)
                    .text_msg("!admin status")
                    .event_id(event_id!("$channel"))
                    .into_raw_sync(),
                from(CHANNEL, ADMIN)
                    .text_msg("!admin status")
                    .event_id(event_id!("$admin-channel"))
                    .into_raw_sync(),
                from(CHANNEL, ALICE)
                    .text_msg("hello")
                    .event_id(event_id!("$hello"))
                    .into_raw_sync(),
                from(CHANNEL, ALICE)
                    .reaction(event_id!("$hello"), "👍")
                    .event_id(event_id!("$tap"))
                    .into_raw_sync(),
            ],
        )
        .await;
    mirror
        .deliver(
            ADMIN_DM,
            vec![
                from(ADMIN_DM, ADMIN)
                    .text_msg("!admin status")
                    .event_id(event_id!("$console"))
                    .into_raw_sync(),
                from(ADMIN_DM, ADMIN)
                    .text_msg("!something else")
                    .event_id(event_id!("$other"))
                    .into_raw_sync(),
                from(ADMIN_DM, ALICE)
                    .text_msg("!admin status")
                    .event_id(event_id!("$guest"))
                    .into_raw_sync(),
                from(ADMIN_DM, &own)
                    .text_msg("!admin status")
                    .event_id(event_id!("$own"))
                    .into_raw_sync(),
            ],
        )
        .await;
    assert_eq!(
        mirror.sent().await,
        [
            (
                CHANNEL.to_owned(),
                "🔒 Admin commands only work in a direct chat with me.".to_owned()
            ),
            (ADMIN_DM.to_owned(), "🤖 test-bot 0.0.0".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_console_command_the_server_sends_twice_is_answered_once() {
    let mirror = mirror_bot().await;
    let asked = || {
        from(ADMIN_DM, ADMIN)
            .text_msg("!admin status")
            .event_id(event_id!("$asked"))
            .into_raw_sync()
    };
    mirror.deliver(ADMIN_DM, vec![asked()]).await;
    mirror.deliver(ADMIN_DM, vec![asked()]).await;
    assert_eq!(mirror.sent().await.len(), 1);
}

/// The number of sync requests the bot made so far.
async fn syncs(server: &Homeserver) -> usize {
    server.requests_to("/sync").await.len()
}

/// Once started, the Matrix side syncs; a failed sync is followed by another one (the loop
/// reconnects), and what arrives then is handled.
#[tokio::test]
async fn the_matrix_side_syncs_and_reconnects_after_a_failed_sync() {
    use mxbot_common::testing::wiremock::{
        matchers::{method, path_regex},
        Mock, ResponseTemplate,
    };
    let mirror = mirror_bot().await;
    Mock::given(method("GET"))
        .and(path_regex(r"/sync$"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(mirror.server.server().server())
        .await;
    let before = syncs(&mirror.server).await;
    let running = tokio::spawn(run_matrix(mirror.bot.clone(), mirror.inbound.clone()));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    // the failed request, then at least two of the reconnected loop
    while syncs(&mirror.server).await < before + 3 {
        assert!(
            std::time::Instant::now() < deadline,
            "the sync did not go on"
        );
        assert!(!running.is_finished(), "the Matrix side ended");
        sleep(Duration::from_millis(50)).await;
    }
    assert!(!running.is_finished(), "the Matrix side ended");
    running.abort();
}
