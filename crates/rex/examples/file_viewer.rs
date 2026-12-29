//! Opens files with `Client::open_items` (letting the server pick the block flavor by type) and
//! drives a file viewer (`com.superlogical.viewer.file`): switch views (table, hex, text), toggle
//! display options, scroll, navigate a multi-file list, step into a folder, and inspect shortcuts.
//!
//! ```sh
//! cargo run --example file_viewer
//! ```

use rex::Client;
use rex::api;
use rex::layout::Layout;
use rex::open::{Item, Scroll, Select, Viewer};
use std::path::PathBuf;
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> rex::Result<()> {
    let dir = make_sample_dir()?;
    let client = Client::builder().name("rex-rs file_viewer").connect().await?;
    let created = client
        .call(api::session::Create {
            label: Some("rex-rs-file-viewer".into()),
            initial_windows: vec![api::session::create::InitialWindow { window_label: None, layout: Layout::shell() }],
            ..Default::default()
        })
        .await?;
    let session_id = created.session_id;

    let result = run(&client, &session_id, &dir).await;
    let _ = client.call(api::session::Destroy { session_id, ..Default::default() }).await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}

async fn run(client: &Client, session_id: &str, dir: &std::path::Path) -> rex::Result<()> {
    client.attach(session_id).await?;

    // Open a CSV and a long text file together; the server detects the first item's type and
    // opens them in a new block beside the focused pane.
    let items =
        [Item::file(dir.join("data.csv").to_string_lossy()), Item::file(dir.join("long.txt").to_string_lossy())];
    let opened = client.open_items(session_id, items).send().await?;
    println!("open_items chose {} for {}", opened.flavor, opened.mime);
    assert!(opened.is_viewer());

    let viewer = Viewer::new(client.clone(), opened.block);
    // Viewer UI actions run once its terminal stream is open.
    let _running = viewer.stream().await?;
    let screen = viewer.terminal();
    screen.wait_for_text("alice", T).await?;
    println!("showing data.csv");

    // Toggle CSV header, switch to hex view and back, and toggle the details inspector.
    viewer.toggle_header().await?;
    viewer.show_view("hex").await?;
    screen.wait_for_text("6e 61 6d 65", T).await?; // "name" in hex
    println!("switched to hex view");
    viewer.toggle_hex().await?;
    screen.wait_for_text("alice", T).await?;
    viewer.toggle_inspector().await?;

    // Move to the second file in the list, toggle line numbers and wrap, and scroll.
    viewer.select(Select::Next).await?;
    screen.wait_for_text("line-001", T).await?;
    viewer.toggle_line_numbers().await?;
    viewer.toggle_wrap().await?;
    viewer.scroll(Scroll::Bottom).await?;
    screen.wait_for_text("line-080", T).await?;
    viewer.scroll(Scroll::Top).await?;
    screen.wait_for_text("line-001", T).await?;
    println!("scrolled long.txt from bottom back to top");

    // Filter the list, clear the filter, and list current shortcuts.
    viewer.filter("data").await?;
    viewer.clear_filter().await?;
    let shortcuts = viewer.shortcuts().await?;
    println!("viewer shortcuts: {} actions", shortcuts.len());
    for action in shortcuts.iter().take(5) {
        println!("  {:18} {:?} — {}", action.method, action.keys, action.title);
    }

    // Show a folder inside the same viewer, enter its file, then go back to the folder.
    let sub = dir.join("sub").to_string_lossy().into_owned();
    assert!(viewer.show([Item::directory(sub).mime("inode/directory")], 0).await?);
    screen.wait_for_text("sub", T).await?;
    viewer.open_entry().await?;
    screen.wait_for_text("inside-sub", T).await?;
    viewer.go_parent().await?;
    println!("entered sub/ and returned with go_parent");

    viewer.close().await?;
    Ok(())
}

fn make_sample_dir() -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("rex-rs-example-fv-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("sub"))?;
    std::fs::write(dir.join("data.csv"), "name,score\nalice,95\nbob,88\n")?;
    let long: String = (1..=80).map(|i| format!("line-{i:03}\n")).collect();
    std::fs::write(dir.join("long.txt"), long)?;
    std::fs::write(dir.join("sub/note.txt"), "inside-sub\n")?;
    Ok(dir)
}
