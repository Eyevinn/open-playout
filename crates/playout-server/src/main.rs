use playout_core::Playlist;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter("info").init();
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "examples/playlist.json".into());
    let playlist = Playlist::from_json(&std::fs::read_to_string(&path)?)?;
    playout_pipeline::init()?;
    tracing::info!(
        items = playlist.items.len(),
        "playlist loaded; playout not yet implemented"
    );
    Ok(())
}
