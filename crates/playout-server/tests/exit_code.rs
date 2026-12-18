//! The process ends through `hard_exit` (no GLib teardown); the exit code must survive it.

use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_playout-server"))
}

#[test]
fn startup_errors_exit_with_code_2() {
    let out = bin()
        .args(["run", "--srt-uri", "srt://127.0.0.1:1?streamid=x"])
        .env_remove("PLAYOUT_ALLOW_EMPTY")
        .env_remove("PLAYOUT_PLAYLIST_JSON")
        .env_remove("PLAYOUT_PLAYLIST_URL")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no playlist"), "{err}");
}

#[test]
fn help_exits_zero() {
    let out = bin().arg("--help").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn the_example_playlist_is_valid() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/playlist.json"
    ))
    .unwrap();
    playout_core::Playlist::from_json(&text).expect("examples/playlist.json must be valid");
    assert!(
        !text.contains("audio_flows"),
        "audio_flows is not supported yet"
    );
}
