//! Subscribes to Rex 1.1 events (`BlockCreated`, `BlockEvent`, `BlockClosed`, and plugin/creator
//! updates), creates terminal and audio blocks, decodes typed block events, and steps back
//! through focus history with `server.focus_history.reverse`.
//!
//! ```sh
//! cargo run --example watch_blocks
//! ```

use rex::Client;
use rex::api::events::{ServerEvent, SessionEvent};
use rex::api::{self, BlockEventKind, audio};
use rex::layout::Layout;
use std::time::Duration;

const T: Duration = Duration::from_secs(10);

#[tokio::main]
async fn main() -> rex::Result<()> {
    let client = Client::builder().name("rex-rs watch_blocks").connect().await?;

    let created = client
        .call(api::session::Create {
            label: Some("rex-rs-watch-blocks".into()),
            initial_windows: vec![api::session::create::InitialWindow {
                window_label: None,
                layout: Layout::hsplit(Layout::shell().label("left"), Layout::shell().label("right")),
            }],
            ..Default::default()
        })
        .await?;
    let session_id = created.session_id;
    let blocks = &created.initial_windows[0].block_ids;

    let result = run(&client, &session_id, blocks).await;
    let _ = client.call(api::session::Destroy { session_id, ..Default::default() }).await;
    result
}

async fn run(client: &Client, session_id: &str, blocks: &[String]) -> rex::Result<()> {
    // Subscribe before calling methods so no events are missed between calls and reads.
    let mut events = client.events();
    client.attach(session_id).await?;

    // Switch focus between the two panes, then step back with `server.focus_history.reverse`.
    client.call(api::session::FocusBlock { session_id: session_id.into(), block_id: Some(blocks[0].clone()) }).await?;
    client.call(api::session::FocusBlock { session_id: session_id.into(), block_id: Some(blocks[1].clone()) }).await?;
    let back = client
        .call(api::server::focus_history::Reverse { session_id: Some(session_id.into()), ..Default::default() })
        .await?;
    println!("focus_history.reverse: reversed={} block={:?}", back.reversed, back.block_id);

    // Create a microphone audio block and read its status (decodes even without an audio driver).
    let mic = client.new_block(session_id, audio::MicrophoneOptions {}).label("mic").create().await?;
    let status = client.call_block(&mic, audio::Status {}).await?;
    println!(
        "audio block {}: flavor={} backend={} ready={} problems={}",
        mic.block_id,
        status.flavor,
        status.backend,
        status.ready,
        status.problems.len()
    );

    // Close the audio block so we see both `block_created` (with creator/flavor/UI) and
    // `block_closed` (with reason) on the event stream.
    client
        .call(api::block::Close {
            session_id: session_id.into(),
            block_id: Some(mic.block_id.clone()),
            ..Default::default()
        })
        .await?;

    let mut saw_created = false;
    let mut saw_closed = false;
    let deadline = tokio::time::Instant::now() + T;
    while !(saw_created && saw_closed) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let Ok(Ok(ev)) = tokio::time::timeout(remaining, events.recv()).await else {
            break;
        };
        match ev.event {
            ServerEvent::BlockCreatorsChanged(c) => {
                println!("[seq {}] block_creators_changed generation={}", ev.seq, c.generation);
            }
            ServerEvent::PluginsChanged(p) => {
                println!("[seq {}] plugins_changed generation={}", ev.seq, p.generation);
            }
            ServerEvent::Session(env) if env.session_id == session_id => match env.event {
                SessionEvent::BlockCreated(b) => {
                    println!(
                        "[seq {}] block_created id={} creator={:?} flavor={:?} label={:?} ui={:?}",
                        ev.seq, b.block_id, b.creator_name, b.flavor, b.label, b.ui
                    );
                    if b.block_id == mic.block_id {
                        saw_created = true;
                    }
                }
                SessionEvent::BlockClosed(b) => {
                    println!(
                        "[seq {}] block_closed id={} creator={:?} reason={:?}",
                        ev.seq, b.block_id, b.creator_name, b.reason
                    );
                    if b.block_id == mic.block_id {
                        saw_closed = true;
                    }
                }
                SessionEvent::BlockAvailabilityChanged(a) => {
                    println!("[seq {}] block_availability_changed id={} {:?}", ev.seq, a.block_id, a.availability);
                }
                SessionEvent::BlockEvent(be) => match be.decode() {
                    BlockEventKind::Audio(a) => {
                        println!("[seq {}] audio event on {}: {:?}", ev.seq, be.block_id, a);
                    }
                    BlockEventKind::Terminal(t) => {
                        println!("[seq {}] terminal event on {}: {}", ev.seq, be.block_id, t.name());
                    }
                    other => {
                        println!("[seq {}] block event on {}: {:?}", ev.seq, be.block_id, other);
                    }
                },
                _ => {}
            },
            _ => {}
        }
    }
    Ok(())
}
