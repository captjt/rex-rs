//! Sends structured input to a terminal with `Terminal::input` (`InputPart`), submits multi-line
//! text, interrupts a running command, and drives another block that presents a terminal interface
//! (a file browser) through `Terminal`.
//!
//! ```sh
//! cargo run --example terminal_input
//! ```

use rex::api::{self, terminal as t};
use rex::files::FileBrowser;
use rex::layout::Layout;
use rex::{BlockRef, Client, InputPart, Terminal};
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> rex::Result<()> {
    let client = Client::builder().name("rex-rs terminal_input").connect().await?;
    let created = client
        .call(api::session::Create {
            label: Some("rex-rs-terminal-input".into()),
            initial_windows: vec![api::session::create::InitialWindow { window_label: None, layout: Layout::shell() }],
            ..Default::default()
        })
        .await?;
    let session_id = created.session_id;
    let shell_block = BlockRef::new(&session_id, &created.initial_windows[0].block_ids[0]);

    let result = run(&client, &shell_block).await;
    let _ = client.call(api::session::Destroy { session_id, ..Default::default() }).await;
    result
}

async fn run(client: &Client, shell_block: &BlockRef) -> rex::Result<()> {
    client.attach(&shell_block.session_id).await?;
    let term = Terminal::new(client.clone(), shell_block.clone());
    term.wait_for(T, |s| !s.trim().is_empty()).await?;

    // Send keys, plain text, and Enter in a single write so no other input lands between them.
    term.write("discard-this").await?;
    term.input([InputPart::key("ctrl+u"), InputPart::text("echo atomic-input-ok"), InputPart::key("enter")]).await?;
    term.wait_for_line("atomic-input-ok", T).await?;
    println!("atomic input: ok");

    // Interrupt a running program with Ctrl-C encoded for the terminal's keyboard modes.
    term.send_line("sleep 60").await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    term.interrupt().await?;
    println!("interrupt: ok");

    // Submit pastes text and presses Enter in one write, whether bracketed paste is on or off.
    term.submit("echo submitted-$((6 * 7))").await?;
    term.wait_for_line("submitted-42", T).await?;
    println!("submit: ok");

    // `Terminal` also drives any other block that presents a terminal UI (such as a file browser,
    // file viewer, or plugin block). On the first call, `Terminal::new` discovers the block's
    // creator and caches it for later calls; `Terminal::with_creator` skips the lookup.
    let browser = FileBrowser::open(client, &shell_block.session_id, None).await?;
    let _running = browser.stream().await?;

    let browser_term = Terminal::new(client.clone(), browser.block().clone());
    browser_term.wait_for(T, |s| !s.trim().is_empty()).await?;
    let size = browser_term.call(t::Size {}).await?;
    println!("browser terminal UI: {}x{} (via auto-detected creator)", size.columns, size.rows);

    browser.close().await?;
    Ok(())
}
