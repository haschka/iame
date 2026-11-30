//! Test peer for local development: logs in as a user on a test homeserver,
//! opens an encrypted DM with a target user and sends text and an image.
//! Replies "echo: …" to every text message it receives.
//!
//! usage: cargo run --example testbot -- <homeserver> <user> <password> <target> <store-dir> [image]
#![recursion_limit = "512"]

use std::time::Duration;

use matrix_sdk::{
    Client, Room, RoomState,
    attachment::AttachmentConfig,
    config::SyncSettings,
    ruma::{
        UserId,
        events::room::{
            member::StrippedRoomMemberEvent,
            message::{MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent},
        },
    },
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let (hs, user, pw, target, store) = (&a[1], &a[2], &a[3], &a[4], &a[5]);
    let image = a.get(6).cloned();
    let client = Client::builder().homeserver_url(hs).sqlite_store(store, None).build().await?;
    client.matrix_auth().login_username(user, pw).initial_device_display_name("testbot").await?;
    client.account().set_display_name(Some("Bob Builder")).await?;
    if let Some(img) = &image {
        let data = std::fs::read(img)?;
        let _ = client.account().upload_avatar(&mime_guess::mime::IMAGE_PNG, data).await;
    }
    client.sync_once(SyncSettings::default()).await?;

    client.add_event_handler(|_ev: StrippedRoomMemberEvent, room: Room| async move {
        if room.state() == RoomState::Invited {
            let _ = room.join().await;
        }
    });
    client.add_event_handler(|ev: OriginalSyncRoomMessageEvent, room: Room, client: Client| async move {
        if Some(ev.sender.as_ref()) == client.user_id() {
            return;
        }
        if let MessageType::Text(t) = &ev.content.msgtype {
            println!("bot got: {}", t.body);
            let _ = room.send(RoomMessageEventContent::text_plain(format!("echo: {}", t.body))).await;
        }
    });

    let target = UserId::parse(target)?;
    let room = match client.get_dm_room(&target) {
        Some(r) => r,
        None => client.create_dm(&target).await?,
    };
    println!("dm room: {}", room.room_id());
    let c2 = client.clone();
    tokio::spawn(async move {
        let _ = c2.sync(SyncSettings::default()).await;
    });
    // wait for target to join
    for _ in 0..600 {
        if room.joined_members_count() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = room.sync_members().await;
    }
    println!("target joined, sending");
    room.send(RoomMessageEventContent::text_markdown(
        "Hello **Alice**! This is an *encrypted* message.\nSecond line with a link https://matrix.org",
    ))
    .await?;
    room.send(RoomMessageEventContent::text_plain("Another message from bob, grouped with the one above.")).await?;
    if let Some(img) = &image {
        let data = std::fs::read(img)?;
        room.send_attachment("picture.png", &mime_guess::mime::IMAGE_PNG, data, AttachmentConfig::new()).await?;
    }
    println!("sent");
    loop {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}
