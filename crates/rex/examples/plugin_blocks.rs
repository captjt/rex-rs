//! Discovers block creators, flavors, actions, default keys, plugins, and remote hosts; creates
//! a block dynamically by flavor name and JSON options (`Client::new_block_flavor` and
//! `Layout::flavor(...).options(...)`); inspects `Client::block_info` and
//! `Client::wait_until_available`; and optionally restarts a named local plugin.
//!
//! ```sh
//! cargo run --example plugin_blocks
//! cargo run --example plugin_blocks -- my-plugin-name   # also calls Client::restart_plugin
//! ```

use rex::api;
use rex::layout::Layout;
use rex::{Client, ErrorCode};
use serde_json::json;
use std::time::Duration;

#[tokio::main]
async fn main() -> rex::Result<()> {
    let restart_name = std::env::args().nth(1);
    let client = Client::builder().name("rex-rs plugin_blocks").connect().await?;

    // 1. List every block creator and flavor (built-in and from block plugins), including UI
    //    capabilities, drag/drop/open claims, actions, and default keys.
    let listed = client.block_creators().await?;
    println!("block creators (generation {:?}):", listed.generation);
    for creator in &listed.creators {
        let kind = if creator.is_plugin() {
            format!("plugin {:?}", creator.plugin.as_deref().unwrap_or(""))
        } else {
            "built-in".into()
        };
        let state = if creator.is_available() { "available" } else { "unavailable" };
        println!(
            "  {} ({kind}, {state}) — {} flavor(s), {} method(s), {} default key(s)",
            creator.name,
            creator.flavors.len(),
            creator.api.methods.len(),
            creator.api.keys.len()
        );
        for flavor in &creator.flavors {
            let actions = creator.api.methods.values().filter(|m| m.action.is_some()).count();
            println!(
                "    - {}  ui={:?}  drag={}  drop={:?}  open={}  actions={actions}",
                flavor.flavor,
                flavor.ui,
                flavor.can_drag(),
                flavor.drop,
                flavor.open.len()
            );
        }
    }

    // 2. Inspect server plugins, network plugins, and configured remote hosts.
    let status = client.call(api::server::Status {}).await?;
    println!(
        "server status: {} block plugin(s), {} network plugin(s)",
        status.plugins.len(),
        status.network_plugins.len()
    );
    for plugin in &status.plugins {
        println!("  plugin {}: creators={:?} availability={:?}", plugin.name, plugin.creators, plugin.availability);
    }
    let hosts = client.call(api::hosts::List {}).await?;
    println!("configured remote hosts: {}", hosts.hosts.len());

    // 3. Create blocks dynamically by flavor name + JSON options (the same API works for any
    //    plugin flavor discovered above).
    let layout = Layout::flavor("com.superlogical.viewer.file").options(json!({})).label("dynamic-viewer");
    let created = client
        .call(api::session::Create {
            label: Some("rex-rs-plugin-blocks".into()),
            initial_windows: vec![api::session::create::InitialWindow { window_label: None, layout }],
            ..Default::default()
        })
        .await?;
    let session_id = created.session_id;

    let result = run(&client, &session_id).await;
    let _ = client.call(api::session::Destroy { session_id, ..Default::default() }).await;
    result?;

    // 4. Restart a named local block plugin if passed on the command line.
    if let Some(name) = restart_name {
        match client.restart_plugin(&name).await {
            Ok(()) => println!("restarted plugin {name}"),
            Err(e) if e.code() == Some(&ErrorCode::PluginNotFound) => {
                println!("no block plugin named {name:?} is declared in init.lua");
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

async fn run(client: &Client, session_id: &str) -> rex::Result<()> {
    client.attach(session_id).await?;

    // Create a detached block from a runtime flavor name and JSON options. Add `.host("host:…")`
    // to run the block on a remote host from `hosts.list` inside this session.
    let block = client
        .new_block_flavor(session_id, "com.superlogical.fs.browser", json!({}))
        .label("dynamic-browser")
        .create()
        .await?;

    // Wait out a plugin that is still starting or recovering after a crash.
    client.wait_until_available(&block, Duration::from_secs(10)).await?;
    let info = client.block_info(&block).await?;
    println!(
        "created {} ({:?}): draws_as_terminal={} can_drag={} accepts_file_drop={}",
        block.block_id,
        info.flavor,
        info.draws_as_terminal(),
        info.can_drag(),
        info.accepts_drop("file")
    );
    Ok(())
}
