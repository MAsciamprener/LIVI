// SPDX-FileCopyrightText: 2026 MAsciamprener
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

//! Checks a real Jellyfin server from the command line.
//!
//!   read -rsp "Jellyfin password: " JF_PASSWORD && echo && export JF_PASSWORD
//!   cargo run -p livi-jellyfin --example probe -- SERVER USER
//!   cargo run -p livi-jellyfin --example probe -- SERVER USER list PARENT_ID
//!   cargo run -p livi-jellyfin --example probe -- SERVER USER stream ITEM_ID [audio N] [sub N]
//!
//! The password comes only from `JF_PASSWORD`. The token is never printed:
//! `stream` asks the server for a stream (PlaybackInfo), writes the full
//! playable URL to `JF_URI_FILE` (default /tmp/jf.uri, readable only by you)
//! and prints it with the token masked.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use livi_jellyfin::client::Client;
use livi_jellyfin::{Auth, Device, Items, Profile, Server, Tracks, mask};

const USAGE: &str = "usage: probe SERVER USER [list PARENT_ID | stream ITEM_ID [audio N] [sub N]]";

/// `audio 2 sub 5` after the item id; a missing choice keeps the default
/// (server's audio track, subtitles off).
fn tracks_from(args: &[String]) -> Result<Tracks, String> {
    let mut tracks = Tracks::default();
    for pair in args.chunks(2) {
        let [key, value] = pair else {
            return Err(USAGE.into());
        };
        let n: u32 = value
            .parse()
            .map_err(|_| format!("not a track number: {value}"))?;
        match key.as_str() {
            "audio" => tracks.audio = Some(n),
            "sub" => tracks.subtitle = Some(n),
            _ => return Err(USAGE.into()),
        }
    }
    Ok(tracks)
}

fn device() -> Device {
    Device {
        client: "LIVI".into(),
        name: "LIVI probe".into(),
        id: "livi-probe".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

fn show(title: &str, items: &Items) {
    println!("\n{title} ({} in total):", items.total_record_count);
    for i in &items.items {
        let kind = if i.playable() {
            "play"
        } else if i.is_folder {
            "open"
        } else {
            "    "
        };
        let resume = match i.resume_ms() {
            0 => String::new(),
            ms => format!("  [resume at {}:{:02}]", ms / 60_000, ms / 1000 % 60),
        };
        println!("  {kind}  {}  {}{resume}", i.id, i.label());
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (server, user, rest) = match &args[..] {
        [server, user, rest @ ..] => (server, user, rest),
        _ => return Err(USAGE.into()),
    };
    let password = std::env::var("JF_PASSWORD").map_err(|_| {
        "set JF_PASSWORD first: read -rsp \"Jellyfin password: \" JF_PASSWORD && echo && export JF_PASSWORD"
    })?;

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let client = Client::new(http, Server::parse(server)?);

    let info = client.public_info(&device()).await?;
    println!(
        "server: {} (Jellyfin {})",
        info.server_name.as_deref().unwrap_or("?"),
        info.version.as_deref().unwrap_or("?")
    );

    let auth: Auth = client.sign_in(device(), user, &password).await?;
    println!("signed in as {} ({})", auth.user_name, auth.user_id);

    match rest {
        [] => {
            let views = client.views(&auth).await?;
            show("libraries", &views);
            show("continue watching", &client.resume(&auth, 10).await?);
            if let Some(first) = views.items.first() {
                show(
                    &format!("first 15 in {}", first.name),
                    &client.children(&auth, &first.id, 0, 15).await?,
                );
            }
        }
        [cmd, parent] if cmd == "list" => {
            show(
                &format!("in {parent}"),
                &client.children(&auth, parent, 0, 50).await?,
            );
        }
        [cmd, item, choice @ ..] if cmd == "stream" => {
            let wanted = tracks_from(choice)?;
            let stream = client
                .playback(&auth, item, &Profile::default(), 0, wanted)
                .await?;
            let mark = |on: bool| if on { "*" } else { " " };
            println!("\naudio tracks (* = in this stream):");
            for t in stream.audio_tracks() {
                let on = stream.chosen.audio == Some(t.index);
                println!("  {} audio {}  {}", mark(on), t.index, t.label());
            }
            println!("subtitle tracks (* = burned in):");
            println!("  {} off", mark(stream.chosen.subtitle.is_none()));
            for t in stream.subtitle_tracks() {
                let on = stream.chosen.subtitle == Some(t.index);
                println!("  {} sub {}  {}", mark(on), t.index, t.label());
            }
            let url = stream.url.to_string();
            let path = std::env::var("JF_URI_FILE").unwrap_or_else(|_| "/tmp/jf.uri".into());
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)?;
            f.write_all(url.as_bytes())?;
            println!("\nstream: {}", mask(&url, &auth.token));
            println!("media source: {}", stream.media_source_id);
            println!("play session: {}", stream.play_session_id);
            println!(
                "token in URL: {}",
                if stream.token_in_url {
                    "yes (GStreamer can fetch it as is)"
                } else {
                    "no (the player must send the Authorization header)"
                }
            );
            println!("full URL (with token) written to {path}");
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}
