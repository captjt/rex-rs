//! Creates a file browser (`com.superlogical.fs.browser`), opens its terminal stream so the UI
//! runs, and drives it with typed actions: select, filter, show hidden files, rename, navigate
//! folders, press keys, and inspect its shortcuts.
//!
//! ```sh
//! cargo run --example file_browser
//! ```

use rex::Client;
use rex::api;
use rex::files::{FileBrowser, Select};
use rex::layout::Layout;
use std::path::PathBuf;
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> rex::Result<()> {
    let dir = make_sample_dir()?;
    let client = Client::builder().name("rex-rs file_browser").connect().await?;
    let created = client
        .call(api::session::Create {
            label: Some("rex-rs-file-browser".into()),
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
    let browser = FileBrowser::open(client, session_id, Some(&dir.to_string_lossy())).await?;

    // A file browser's UI runs only while something holds its terminal stream open.
    let _running = browser.stream().await?;
    let screen = browser.terminal();
    screen.wait_for_text("beta.txt", T).await?;

    // Move selection and read the selected entry.
    browser.select(Select::Last).await?;
    println!("last entry: {:?}", browser.selected().await?.map(|i| i.name));
    browser.select(Select::Previous).await?;
    println!("previous entry: {:?}", browser.selected().await?.map(|i| i.name));

    // Filter entries, clear the filter, and toggle dotfiles.
    browser.filter("beta").await?;
    screen.wait_for(T, |s| s.contains("beta.txt") && !s.contains("alpha.txt")).await?;
    println!("filtered to beta.txt");
    browser.clear_filter().await?;
    browser.toggle_hidden().await?;
    screen.wait_for_text(".dotted", T).await?;
    println!("showing hidden files (.dotted visible)");

    // Rename a file and wait for the browser's status line.
    browser.rename(Some("beta.txt"), "gamma.txt").await?;
    screen.wait_for_text("Renamed beta.txt to gamma.txt", T).await?;
    println!("renamed beta.txt -> gamma.txt");

    // Navigate into a subfolder by method, back to the parent, then in again by pressing Enter.
    browser.go_to("sub").await?;
    screen.wait_for_text("inner.txt", T).await?;
    browser.go_parent().await?;
    screen.wait_for_text("gamma.txt", T).await?;
    screen.press("enter").await?;
    screen.wait_for_text("inner.txt", T).await?;
    println!("navigated into sub/ via go_to and Enter");

    // Inspect available shortcuts.
    let shortcuts = browser.shortcuts().await?;
    println!("browser shortcuts: {} actions", shortcuts.len());
    for action in shortcuts.iter().take(5) {
        println!("  {:16} {:?} — {}", action.method, action.keys, action.title);
    }

    browser.close().await?;
    Ok(())
}

fn make_sample_dir() -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("rex-rs-example-fb-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("sub"))?;
    std::fs::write(dir.join("alpha.txt"), "alpha\n")?;
    std::fs::write(dir.join("beta.txt"), "beta\n")?;
    std::fs::write(dir.join(".dotted"), "hidden\n")?;
    std::fs::write(dir.join("sub/inner.txt"), "inside sub\n")?;
    Ok(dir)
}
