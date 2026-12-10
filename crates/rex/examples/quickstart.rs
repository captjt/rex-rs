//! Creates a session with a shell, watches its output stream, runs a command and waits for its
//! output, then destroys the session.
//!
//! ```sh
//! cargo run --example quickstart
//! ```

use rex::api;
use rex::data::TerminalChunk;
use rex::layout::Layout;
use rex::{BlockRef, Client, Terminal};
use std::time::Duration;

#[tokio::main]
async fn main() -> rex::Result<()> {
    let client = Client::builder().name("rex-rs quickstart").connect().await?;
    let version = client.call(api::server::Version {}).await?;
    println!("connected to Rex {} (API revision {})", version.rex_version, client.api_revision());

    let created = client
        .call(api::session::Create {
            label: Some("rex-rs-quickstart".into()),
            initial_windows: vec![api::session::create::InitialWindow { window_label: None, layout: Layout::shell() }],
            ..Default::default()
        })
        .await?;
    let session_id = created.session_id;
    let block_id = created.initial_windows[0].block_ids[0].clone();
    let block = BlockRef::new(&session_id, &block_id);
    println!("created {session_id} with {block_id}");

    let result = run(&client, &block).await;
    client.call(api::session::Destroy { session_id: session_id.clone(), ..Default::default() }).await?;
    println!("destroyed {session_id}");
    result
}

async fn run(client: &Client, block: &BlockRef) -> rex::Result<()> {
    // Attaching lets this connection open the terminal's output stream.
    client.call(api::session::Attach { session_id: block.session_id.clone() }).await?;
    let term = Terminal::new(client.clone(), block.clone());

    // Watch the raw stream briefly: a snapshot of the screen, then Rex's messages and output.
    let mut stream = term.stream().await?;
    while let Ok(Ok(Some(chunk))) = tokio::time::timeout(Duration::from_millis(300), stream.next()).await {
        match chunk {
            TerminalChunk::Output(bytes) => println!("stream: {} bytes of output", bytes.len()),
            TerminalChunk::Resize(r) => println!("stream: terminal is {}x{}", r.cols, r.rows),
            other => println!("stream: {other:?}"),
        }
    }
    stream.close().await?;

    // Run a command and wait for its output line, which the typed command line doesn't match.
    term.send_line("echo hello-from-rex-rs").await?;
    term.wait_for_line("hello-from-rex-rs", Duration::from_secs(10)).await?;
    println!("last lines: {:?}", term.tail(2).await?);

    let shell = term.process().await?.foreground.map(|p| p.name);
    println!("foreground process: {shell:?}");
    Ok(())
}
