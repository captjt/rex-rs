//! Demonstrates drag and drop between blocks and dropping plain text onto a terminal:
//! - dragging a file from a file browser onto a shell on the same host (types its path);
//! - relaying the file's content with `Drag::copy_content` (streams a tar over `rex.data.bytes.v1`
//!   so the shell unpacks a copy in its working directory);
//! - dropping small text inline with `dnd::drop_text`, and pasting >1 MiB of text via
//!   `Terminal::paste` (which automatically falls back to a tar-streamed `text/plain` drop).
//!
//! ```sh
//! cargo run --example drag_and_drop
//! ```

use rex::api::{self, terminal::ShellOptions};
use rex::dnd::{self, Cell};
use rex::files::FileBrowser;
use rex::layout::Layout;
use rex::{BlockRef, Client, Terminal};
use std::path::PathBuf;
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> rex::Result<()> {
    let base = make_sample_dir()?;
    let client = Client::builder().name("rex-rs drag_and_drop").connect().await?;
    let work_dir = base.join("work").to_string_lossy().into_owned();
    let created = client
        .call(api::session::Create {
            label: Some("rex-rs-drag-and-drop".into()),
            initial_windows: vec![api::session::create::InitialWindow {
                window_label: None,
                layout: Layout::terminal(ShellOptions::default().cwd(&work_dir)),
            }],
            ..Default::default()
        })
        .await?;
    let session_id = created.session_id;
    let shell_block = BlockRef::new(&session_id, &created.initial_windows[0].block_ids[0]);

    let result = run(&client, &shell_block, &base).await;
    let _ = client.call(api::session::Destroy { session_id, ..Default::default() }).await;
    let _ = std::fs::remove_dir_all(&base);
    result
}

async fn run(client: &Client, shell_block: &BlockRef, base: &std::path::Path) -> rex::Result<()> {
    client.attach(&shell_block.session_id).await?;
    let shell = Terminal::new(client.clone(), shell_block.clone());
    shell.wait_for(T, |s| !s.trim().is_empty()).await?;

    // Open a file browser on `files/` and hold its stream open so it renders its rows.
    let files_dir = base.join("files").to_string_lossy().into_owned();
    let browser = FileBrowser::open(client, &shell_block.session_id, Some(&files_dir)).await?;
    let _running = browser.stream().await?;
    browser.terminal().wait_for_text("report.txt", T).await?;

    // Find the row that offers `report.txt`.
    let mut found = None;
    for y in 0..8 {
        let drag = browser.drag(Cell { x: 4, y }).await?;
        if drag.items().first().and_then(|i| i.name.as_deref()) == Some("report.txt") {
            found = Some(drag);
            break;
        }
    }
    let drag = found.expect("a row of the browser drags report.txt");

    // 1. Same-host drop sends the path, which the terminal types at the prompt.
    let dropped = drag.drop_on(client, shell.block(), None).await?;
    println!("same-host drop: sent {} stream(s)", dropped.sent);
    shell.wait_for_text("files/report.txt", T).await?;
    shell.interrupt().await?;

    // 2. `copy_content()` forces the cross-host relay path: the file streams as a tar archive
    //    and the terminal unpacks it into its working directory (`work/report.txt`).
    let copied = drag.copy_content().drop_on(client, shell.block(), None).await?;
    println!("copy_content drop: sent {} stream(s)", copied.sent);
    tokio::time::timeout(T, async {
        while !base.join("work/report.txt").exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("copied file lands in work/");
    println!("unpacked copy: {:?}", std::fs::read_to_string(base.join("work/report.txt"))?.trim());
    shell.interrupt().await?;
    browser.close().await?;

    // 3. Small plain-text drop goes inline as base64.
    shell.wait_for_quiet(Duration::from_millis(300), T).await?;
    dnd::drop_text(client, shell.block(), None, "echo dropped-text-ok").await?;
    shell.press("enter").await?;
    shell.wait_for_line("dropped-text-ok", T).await?;
    println!("inline text/plain drop: ok");

    // 4. A paste larger than the 1 MiB control frame limit falls back to a tar-wrapped
    //    `text/plain` drop over `rex.data.bytes.v1` (up to 2 MB on a terminal).
    let line = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\n";
    let lines = 19_000usize; // ~1.20 MB
    let mut big = String::with_capacity(line.len() * lines + 16);
    for _ in 0..lines {
        big.push_str(line);
    }
    shell.wait_for_quiet(Duration::from_millis(300), T).await?;
    shell
        .send_line(format!(
            "stty -echo && echo paste-ready && head -n {lines} > pasted.txt && stty echo && echo paste-done"
        ))
        .await?;
    shell.wait_for_line("paste-ready", T).await?;
    shell.paste(big).await?;
    shell.wait_for_line("paste-done", T).await?;
    let bytes = std::fs::metadata(base.join("work/pasted.txt"))?.len();
    println!("large paste over bytes.v1: received {bytes} bytes");
    Ok(())
}

fn make_sample_dir() -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir().join(format!("rex-rs-example-dnd-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(base.join("files"))?;
    std::fs::create_dir_all(base.join("work"))?;
    std::fs::write(base.join("files/report.txt"), "quarterly numbers\n")?;
    Ok(base)
}
