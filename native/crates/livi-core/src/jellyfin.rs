// SPDX-FileCopyrightText: 2026 MAsciamprener
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

//! Jellyfin as a branch of the file player. Its folders and videos are
//! addressed by `jellyfin:` paths, so they travel through `FilesOpen` and
//! `FilesPlay`, the folder list and the video plane like files on a disk,
//! and a video waits for park like any other.
//!
//! - `jellyfin:` is the top: Continue Watching and the user's libraries.
//! - `jellyfin:/<id>/<id>` is a folder, as the trail of ids from the top, so
//!   its parent is the trail without its last id.
//! - `jellyfin:/<id>/<id>/@<id>` is a video inside that folder.
//!
//! The account (server, user and token, never the password) is kept in its
//! own private file, not in the config, which every client can read.

use std::path::{Path, PathBuf};

#[cfg(feature = "net")]
mod relay;

use livi_core_proto::state::{self, Entry, Folder, JELLYFIN_ROOT};
use livi_output_proto::redact::redact;
use serde::{Deserialize, Serialize};

const FILE: &str = "jellyfin.json";
const RESUME: &str = "resume";
const RESUME_NAME: &str = "Continue Watching";
const ITEM: char = '@';
/// Libraries with nothing the Pi plays.
const NOT_VIDEO: [&str; 5] = ["music", "books", "photos", "livetv", "playlists"];
pub const PROGRESS_EVERY_MS: u32 = 10_000;

/// Where a `jellyfin:` path points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spot {
    Top,
    Folder(Vec<String>),
    Item { trail: Vec<String>, id: String },
}

fn id_like(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub fn spot(path: &str) -> Option<Spot> {
    let rest = path.strip_prefix(JELLYFIN_ROOT)?;
    if rest.is_empty() || rest == "/" {
        return Some(Spot::Top);
    }
    let mut trail: Vec<String> = rest
        .strip_prefix('/')?
        .split('/')
        .map(str::to_owned)
        .collect();
    let last = trail.pop()?;
    if !trail.iter().all(|p| id_like(p)) {
        return None;
    }
    match last.strip_prefix(ITEM) {
        Some(id) if id_like(id) && !trail.is_empty() => Some(Spot::Item {
            trail,
            id: id.to_owned(),
        }),
        Some(_) => None,
        None if id_like(&last) => {
            trail.push(last);
            Some(Spot::Folder(trail))
        }
        None => None,
    }
}

pub fn folder_path(trail: &[String]) -> String {
    let mut out = String::from(JELLYFIN_ROOT);
    for id in trail {
        out.push('/');
        out.push_str(id);
    }
    out
}

pub fn item_path(trail: &[String], id: &str) -> String {
    format!("{}/{ITEM}{id}", folder_path(trail))
}

fn parent_of(trail: &[String]) -> String {
    folder_path(&trail[..trail.len().saturating_sub(1)])
}

/// Where ".." goes from the folder at `path`: none from the top.
pub fn parent_path(path: &str) -> Option<String> {
    match spot(path)? {
        Spot::Top => None,
        Spot::Folder(trail) => Some(parent_of(&trail)),
        Spot::Item { trail, .. } => Some(folder_path(&trail)),
    }
}

/// One video in the play queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Video {
    pub id: String,
    pub path: String,
    pub name: String,
    pub series: Option<String>,
    pub duration_ms: u32,
    pub resume_ms: u32,
}

fn clamp_ms(ms: u64) -> u32 {
    u32::try_from(ms).unwrap_or(u32::MAX)
}

fn video(trail: &[String], item: &livi_jellyfin::Item) -> Video {
    Video {
        id: item.id.clone(),
        path: item_path(trail, &item.id),
        name: item.label(),
        series: item.series_name.clone().filter(|s| !s.is_empty()),
        duration_ms: item.duration_ms().map_or(0, clamp_ms),
        resume_ms: clamp_ms(item.resume_ms()),
    }
}

/// A Continue Watching line names the series too: it mixes several.
fn resume_label(item: &livi_jellyfin::Item) -> String {
    match item.series_name.as_deref().filter(|s| !s.is_empty()) {
        Some(series) => format!("{series} \u{b7} {}", item.label()),
        None => item.label(),
    }
}

/// A picture an entry of the shown folder wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtAsk {
    /// The entry's path, which the picture is shown by.
    pub path: String,
    pub item: String,
    pub tag: String,
}

impl ArtAsk {
    /// The same picture has the same item and tag, whatever entry shows it.
    fn key(&self) -> String {
        format!("{}/{}", self.item, self.tag)
    }
}

/// The most entries of one folder that get a picture.
const ART_MOST: usize = 200;
/// Pictures kept for going back to a folder; past it the oldest go.
const ART_KEEP: usize = 600;
/// How tall a list picture is asked for: twice a row on the biggest screen.
#[cfg_attr(not(feature = "net"), allow(dead_code))]
pub const ART_HEIGHT: u32 = 96;

fn art_asks(paths: &[Entry], items: &[&livi_jellyfin::Item]) -> Vec<ArtAsk> {
    paths
        .iter()
        .zip(items)
        .take(ART_MOST)
        .filter_map(|(e, i)| {
            let (item, tag) = i.picture()?;
            Some(ArtAsk {
                path: e.path.clone(),
                item: item.to_owned(),
                tag: tag.to_owned(),
            })
        })
        .collect()
}

/// What a folder lists: folders and videos.
fn listed(i: &livi_jellyfin::Item) -> bool {
    i.is_folder || i.playable()
}

/// The libraries the top lists: none of the kinds the Pi does not play.
fn video_library(v: &livi_jellyfin::Item) -> bool {
    v.collection_type
        .as_deref()
        .is_none_or(|c| !NOT_VIDEO.contains(&c))
}

fn entries(trail: &[String], items: &[livi_jellyfin::Item]) -> Vec<Entry> {
    let resume = trail.last().is_some_and(|l| l == RESUME);
    items
        .iter()
        .filter(|i| listed(i))
        .map(|i| {
            let mut down = trail.to_vec();
            down.push(i.id.clone());
            Entry {
                name: if resume { resume_label(i) } else { i.label() },
                path: if i.is_folder {
                    folder_path(&down)
                } else {
                    item_path(trail, &i.id)
                },
                folder: i.is_folder,
                video: !i.is_folder,
            }
        })
        .collect()
}

fn top(views: &[livi_jellyfin::Item]) -> Folder {
    let mut entries = vec![Entry {
        name: RESUME_NAME.into(),
        path: folder_path(&[RESUME.into()]),
        folder: true,
        video: false,
    }];
    entries.extend(views.iter().filter(|v| video_library(v)).map(|v| Entry {
        name: v.name.clone(),
        path: folder_path(std::slice::from_ref(&v.id)),
        folder: true,
        video: false,
    }));
    Folder {
        path: JELLYFIN_ROOT.into(),
        name: "Jellyfin".into(),
        parent: None,
        entries,
        error: None,
    }
}

/// The host of the server address, for a message.
fn host(server: &str) -> String {
    livi_jellyfin::Server::parse(server)
        .ok()
        .and_then(|s| s.url().host_str().map(str::to_owned))
        .unwrap_or_else(|| server.trim().to_owned())
}

const SIGN_IN: &str =
    "Sign in to Jellyfin under Settings, General, Tab Settings, Media, Sources, Jellyfin.";

/// A failed request said for someone in the driver's seat: what is wrong,
/// what to try, then the technical cause for a log or a bug report.
pub fn explain(e: &livi_jellyfin::Error, server: &str) -> String {
    use livi_jellyfin::Error;
    let said = match e {
        Error::Network(_) => format!(
            "Cannot reach the Jellyfin server at {}. Check the hotspot or Wi-Fi, \
             and that the server is on.",
            host(server)
        ),
        Error::Status(code) if *code >= 500 => format!(
            "The Jellyfin server at {} has a problem (HTTP {code}). Try again later.",
            host(server)
        ),
        Error::Status(404) => "Jellyfin no longer has this. Go back and open it again.".into(),
        Error::Status(code) => format!("The Jellyfin server refused this (HTTP {code})."),
        Error::BadServer(_) => "The Jellyfin server address is not valid. Change it under \
             Settings, General, Tab Settings, Media, Sources, Jellyfin."
            .into(),
        Error::Unauthorized => format!("Jellyfin signed LIVI out. {SIGN_IN}"),
        Error::Parse(_) => "The Jellyfin server gave an answer LIVI does not understand.".into(),
    };
    match e {
        Error::Network(why) | Error::Parse(why) => redact(&format!("{said} ({why})")),
        _ => said,
    }
}

/// What is kept on disk. The device id outlives a sign-out, so the server
/// keeps seeing one LIVI rather than a new device per sign-in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Stored {
    device_id: String,
    server: String,
    user_id: String,
    user_name: String,
    token: String,
    prefs: Prefs,
}

/// The languages last picked, carried to the next video: most files have
/// several tracks, and the same choice is wanted episode after episode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Prefs {
    /// No language: the server's own choice.
    audio: Option<String>,
    /// No language: subtitles off.
    subtitles: Option<String>,
}

fn speaks(t: &livi_jellyfin::MediaTrack, language: &str) -> bool {
    t.language
        .as_deref()
        .is_some_and(|l| l.eq_ignore_ascii_case(language))
}

/// The tracks `prefs` asks for among `tracks`; a language the file lacks
/// leaves that choice to the server (audio) or off (subtitles).
fn preferred(tracks: &[livi_jellyfin::MediaTrack], prefs: &Prefs) -> livi_jellyfin::Tracks {
    let audio = prefs.audio.as_deref().and_then(|l| {
        tracks
            .iter()
            .find(|t| t.is_audio() && speaks(t, l))
            .map(|t| t.index)
    });
    let subtitle = prefs.subtitles.as_deref().and_then(|l| {
        let mut subs = tracks.iter().filter(|t| t.is_subtitle() && speaks(t, l));
        let first = subs.clone().next();
        subs.find(|t| !t.is_forced).or(first).map(|t| t.index)
    });
    livi_jellyfin::Tracks { audio, subtitle }
}

fn options(
    tracks: &[livi_jellyfin::MediaTrack],
    keep: impl Fn(&livi_jellyfin::MediaTrack) -> bool,
    on: Option<u32>,
) -> Vec<state::TrackOption> {
    tracks
        .iter()
        .filter(|t| keep(t))
        .map(|t| state::TrackOption {
            index: t.index,
            label: t.label(),
            on: on == Some(t.index),
        })
        .collect()
}

impl Stored {
    fn load(file: &Path) -> Self {
        std::fs::read(file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self, file: &Path) {
        let Ok(text) = serde_json::to_vec_pretty(self) else {
            return;
        };
        if let Err(e) = livi_base::fs::write_atomic(file, text, livi_base::fs::PRIVATE) {
            eprintln!("[jellyfin] account not saved: {e}");
        }
    }

    fn signed_in(&self) -> bool {
        !self.server.is_empty() && !self.user_id.is_empty() && !self.token.is_empty()
    }
}

fn new_device_id() -> String {
    livi_crypto::random_bytes::<16>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The playing video, for the server's resume points.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Session {
    item: String,
    play_session: String,
    reported_ms: u32,
    tracks: Vec<livi_jellyfin::MediaTrack>,
    chosen: livi_jellyfin::Tracks,
}

pub struct Jelly {
    file: PathBuf,
    stored: Stored,
    session: Option<Session>,
    /// Tracks picked for one video, used when its stream is rebuilt.
    pick: Option<(String, livi_jellyfin::Tracks)>,
    name: String,
    /// The pictures the folder last read wants, until the player takes them.
    asks: Vec<ArtAsk>,
    /// Pictures fetched, by [`ArtAsk::key`], oldest first.
    art: std::collections::HashMap<String, String>,
    art_order: std::collections::VecDeque<String>,
    pub view: state::Jellyfin,
    #[cfg(feature = "net")]
    http: Option<reqwest::Client>,
    #[cfg(feature = "net")]
    relay: Option<relay::Relay>,
}

pub type Result<T> = std::result::Result<T, String>;

/// Pictures fetched for the folder at `folder`: each ask and its JPEG in base64.
pub struct ArtBatch {
    pub folder: String,
    pub art: Vec<(ArtAsk, String)>,
}

impl Jelly {
    pub fn load(user_data: &Path) -> Self {
        let file = user_data.join(FILE);
        let mut stored = Stored::load(&file);
        if stored.device_id.is_empty() {
            stored.device_id = new_device_id();
            stored.save(&file);
        }
        let mut j = Self {
            file,
            stored,
            session: None,
            pick: None,
            name: String::new(),
            asks: Vec::new(),
            art: std::collections::HashMap::new(),
            art_order: std::collections::VecDeque::new(),
            view: state::Jellyfin::default(),
            #[cfg(feature = "net")]
            http: None,
            #[cfg(feature = "net")]
            relay: None,
        };
        j.settle(None);
        j
    }

    fn settle(&mut self, error: Option<String>) {
        self.view = state::Jellyfin {
            signed_in: self.stored.signed_in(),
            server: self.stored.server.clone(),
            user: self.stored.user_name.clone(),
            busy: false,
            error: error.map(|e| redact(&e)),
            audio: Vec::new(),
            subtitles: Vec::new(),
            art: Default::default(),
        };
        self.show_tracks();
    }

    fn show_tracks(&mut self) {
        let (audio, subtitles) = match &self.session {
            Some(s) => (
                options(
                    &s.tracks,
                    livi_jellyfin::MediaTrack::is_audio,
                    s.chosen.audio,
                ),
                options(
                    &s.tracks,
                    livi_jellyfin::MediaTrack::is_subtitle,
                    s.chosen.subtitle,
                ),
            ),
            None => (Vec::new(), Vec::new()),
        };
        self.view.audio = audio;
        self.view.subtitles = subtitles;
    }

    /// Picks the tracks for the playing video and remembers their languages
    /// for the next ones. The caller restarts the stream to apply them.
    pub fn choose(&mut self, audio: Option<u32>, subtitle: Option<u32>) -> bool {
        let Some(s) = &self.session else {
            return false;
        };
        let language = |i: u32| {
            s.tracks
                .iter()
                .find(|t| t.index == i)
                .and_then(|t| t.language.clone())
        };
        if let Some(l) = audio.and_then(language) {
            self.stored.prefs.audio = Some(l);
        }
        self.stored.prefs.subtitles = subtitle.and_then(language);
        self.pick = Some((s.item.clone(), livi_jellyfin::Tracks { audio, subtitle }));
        self.stored.save(&self.file);
        true
    }

    /// Shows the pictures of the folder just read that were fetched before,
    /// and returns the ones still to fetch.
    pub fn art_for_folder(&mut self) -> Vec<ArtAsk> {
        let asks = std::mem::take(&mut self.asks);
        self.view.art.clear();
        let mut missing = Vec::new();
        for a in asks {
            match self.art.get(&a.key()) {
                Some(b64) => {
                    self.view.art.insert(a.path, b64.clone());
                }
                None => missing.push(a),
            }
        }
        missing
    }

    /// Keeps a fetched picture, and shows it if its folder is still shown.
    pub fn art_fetched(&mut self, ask: ArtAsk, b64: String, shown: bool) {
        let key = ask.key();
        if self.art.insert(key.clone(), b64.clone()).is_none() {
            self.art_order.push_back(key);
        }
        while self.art_order.len() > ART_KEEP {
            if let Some(old) = self.art_order.pop_front() {
                self.art.remove(&old);
            }
        }
        if shown {
            self.view.art.insert(ask.path, b64);
        }
    }

    pub fn art_clear(&mut self) {
        self.view.art.clear();
    }

    /// Fetches `asks` on their own task, in batches to `to`; dropping the
    /// handle does not stop it, aborting it does.
    pub fn fetch_art(
        &mut self,
        asks: Vec<ArtAsk>,
        folder: String,
        to: tokio::sync::mpsc::UnboundedSender<ArtBatch>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if asks.is_empty() || !self.signed_in() {
            return None;
        }
        let auth = self.auth();
        net::fetch_art(self, auth, asks, folder, to)
    }

    /// How this LIVI shows in the server's dashboard: the car's name.
    pub fn named(&mut self, name: &str) {
        name.clone_into(&mut self.name);
    }

    pub fn signed_in(&self) -> bool {
        self.stored.signed_in()
    }

    pub fn busy(&mut self) {
        self.view.busy = true;
        self.view.error = None;
    }

    fn device(&self) -> livi_jellyfin::Device {
        let name = self.name.trim();
        livi_jellyfin::Device {
            client: "LIVI".into(),
            name: if name.is_empty() { "LIVI" } else { name }.into(),
            id: self.stored.device_id.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn auth(&self) -> livi_jellyfin::Auth {
        livi_jellyfin::Auth {
            device: self.device(),
            user_id: self.stored.user_id.clone(),
            user_name: self.stored.user_name.clone(),
            token: self.stored.token.clone(),
        }
    }

    fn forget(&mut self, why: Option<String>) {
        self.stored.token.clear();
        self.stored.user_id.clear();
        self.session = None;
        self.stored.save(&self.file);
        self.settle(why);
    }

    /// Turns an answer into the error to show; a refused token signs out.
    fn check<T>(&mut self, r: std::result::Result<T, livi_jellyfin::Error>) -> Result<T> {
        match r {
            Ok(v) => Ok(v),
            Err(livi_jellyfin::Error::Unauthorized) => {
                self.forget(Some("The server refused LIVI. Sign in again.".into()));
                Err(explain(
                    &livi_jellyfin::Error::Unauthorized,
                    &self.stored.server,
                ))
            }
            Err(e) => {
                let e = explain(&e, &self.stored.server);
                self.view.error = Some(e.clone());
                Err(e)
            }
        }
    }

    /// The folder at `path`, or the error to show.
    pub async fn folder(&mut self, path: &str) -> Result<Folder> {
        if !self.signed_in() {
            return Err(SIGN_IN.into());
        }
        let auth = self.auth();
        match spot(path).ok_or("not a Jellyfin folder")? {
            Spot::Top => {
                let views = net::views(self, &auth).await;
                let views = self.check(views)?;
                self.view.error = None;
                let folder = top(&views.items);
                let shown: Vec<_> = views.items.iter().filter(|v| video_library(v)).collect();
                self.asks = art_asks(&folder.entries[1..], &shown);
                Ok(folder)
            }
            Spot::Folder(trail) => {
                let items = self.list(&auth, &trail).await?;
                let title = match trail.last().map(String::as_str) {
                    Some(RESUME) => RESUME_NAME.to_owned(),
                    Some(id) => net::item(self, &auth, id)
                        .await
                        .map(|i| i.name)
                        .unwrap_or_default(),
                    None => String::new(),
                };
                self.view.error = None;
                let listed_items: Vec<_> = items.iter().filter(|i| listed(i)).collect();
                let entries = entries(&trail, &items);
                self.asks = art_asks(&entries, &listed_items);
                Ok(Folder {
                    path: folder_path(&trail),
                    name: title,
                    parent: Some(parent_of(&trail)),
                    entries,
                    error: None,
                })
            }
            Spot::Item { .. } => Err("not a folder".into()),
        }
    }

    async fn list(
        &mut self,
        auth: &livi_jellyfin::Auth,
        trail: &[String],
    ) -> Result<Vec<livi_jellyfin::Item>> {
        let items = match trail.last().map(String::as_str) {
            Some(RESUME) => net::resume(self, auth).await,
            Some(id) => net::children(self, auth, id).await,
            None => return Ok(Vec::new()),
        };
        self.check(items).map(|i| i.items)
    }

    /// The videos of the folder holding `path` and where `path` is among them.
    pub async fn queue(&mut self, path: &str) -> Result<(Vec<Video>, usize)> {
        let Some(Spot::Item { trail, id }) = spot(path) else {
            return Err("not a Jellyfin video".into());
        };
        if !self.signed_in() {
            return Err(SIGN_IN.into());
        }
        let auth = self.auth();
        let videos: Vec<Video> = self
            .list(&auth, &trail)
            .await?
            .iter()
            .filter(|i| i.playable())
            .map(|i| video(&trail, i))
            .collect();
        if let Some(at) = videos.iter().position(|v| v.id == id) {
            return Ok((videos, at));
        }
        let one = net::item(self, &auth, &id).await;
        let one = self.check(one)?;
        if !one.playable() {
            return Err("not a video".into());
        }
        Ok((vec![video(&trail, &one)], 0))
    }

    /// The stream URL for `v`. It holds the token: never print it unmasked.
    pub async fn stream(&mut self, v: &Video) -> Result<String> {
        if !self.signed_in() {
            return Err(SIGN_IN.into());
        }
        let auth = self.auth();
        let picked = match &self.pick {
            Some((item, t)) if *item == v.id => Some(*t),
            _ => None,
        };
        let asked = picked.unwrap_or_default();
        let stream = net::playback(self, &auth, &v.id, asked).await;
        let mut stream = self.check(stream)?;
        if picked.is_none() {
            let p = preferred(&stream.tracks, &self.stored.prefs);
            let want = livi_jellyfin::Tracks {
                audio: p.audio.or(stream.chosen.audio),
                subtitle: p.subtitle,
            };
            if want != stream.chosen {
                let again = net::playback(self, &auth, &v.id, want).await;
                stream = self.check(again)?;
            }
        }
        if !stream.token_in_url {
            return Err("the server's stream needs a header LIVI cannot send".into());
        }
        self.view.error = None;
        self.session = Some(Session {
            item: v.id.clone(),
            play_session: stream.play_session_id.clone(),
            reported_ms: 0,
            tracks: stream.tracks.clone(),
            chosen: stream.chosen,
        });
        self.show_tracks();
        Ok(net::local(self, stream.url.as_str()).await)
    }

    pub fn started(&mut self, at_ms: u32) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        s.reported_ms = at_ms;
        let s = s.clone();
        let auth = self.auth();
        net::report(self, auth, s, at_ms, net::Report::Playing);
    }

    /// Every [`PROGRESS_EVERY_MS`] of playback, and on every pause.
    pub fn progress(&mut self, at_ms: u32, paused: bool) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if !paused && at_ms.abs_diff(s.reported_ms) < PROGRESS_EVERY_MS {
            return;
        }
        s.reported_ms = at_ms;
        let s = s.clone();
        let auth = self.auth();
        net::report(self, auth, s, at_ms, net::Report::Progress { paused });
    }

    pub fn stopped(&mut self, at_ms: u32) {
        let Some(s) = self.session.take() else {
            return;
        };
        self.show_tracks();
        let auth = self.auth();
        net::report(self, auth, s, at_ms, net::Report::Stopped);
    }

    pub async fn sign_in(&mut self, server: &str, user: &str, password: &str) {
        let device = self.device();
        match net::sign_in(self, server, device, user, password).await {
            Ok(auth) => {
                self.stored.server = server.trim().to_owned();
                self.stored.user_id = auth.user_id;
                self.stored.user_name = auth.user_name;
                self.stored.token = auth.token;
                self.stored.save(&self.file);
                println!("[jellyfin] signed in as {}", self.stored.user_name);
                self.settle(None);
            }
            Err(e) => {
                let e = match e {
                    livi_jellyfin::Error::Unauthorized => "wrong user name or password".into(),
                    e => e.to_string(),
                };
                eprintln!("[jellyfin] sign-in failed: {}", redact(&e));
                self.settle(Some(e));
            }
        }
    }

    /// Revokes the token on the server where it can, then forgets it.
    pub async fn sign_out(&mut self) {
        if self.signed_in() {
            let auth = self.auth();
            if let Err(e) = net::sign_out(self, &auth).await {
                eprintln!("[jellyfin] the server did not confirm the sign-out: {e}");
            }
        }
        println!("[jellyfin] signed out");
        self.forget(None);
    }
}

#[cfg(feature = "net")]
mod net {
    use std::time::Duration;

    use livi_jellyfin::client::Client;
    use livi_jellyfin::{Auth, Device, Error, Item, Items, Profile, Server, Stream, Tracks};

    use super::{ArtAsk, ArtBatch, Jelly, Session};

    const PAGE: u32 = 500;
    /// Pictures fetched at once, and sent to the player together.
    const ART_AT_ONCE: usize = 6;
    const ART_BATCH: usize = 12;
    /// A picture bigger than this is not a list thumbnail: it is left out.
    const ART_MAX_BYTES: usize = 256 * 1024;

    pub fn fetch_art(
        j: &mut Jelly,
        auth: Auth,
        asks: Vec<ArtAsk>,
        folder: String,
        to: tokio::sync::mpsc::UnboundedSender<ArtBatch>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        use base64::Engine;
        use futures_util::StreamExt;
        let c = signed(j).ok()?;
        Some(tokio::spawn(async move {
            let (c, auth) = (&c, &auth);
            let mut batches = futures_util::stream::iter(asks)
                .map(|a| async move {
                    let got = c.image(auth, &a.item, &a.tag, super::ART_HEIGHT).await;
                    (a, got)
                })
                .buffer_unordered(ART_AT_ONCE)
                .ready_chunks(ART_BATCH);
            while let Some(batch) = batches.next().await {
                let mut art = Vec::new();
                let mut unreachable = None;
                for (a, got) in batch {
                    match got {
                        Ok(b) if !b.is_empty() && b.len() <= ART_MAX_BYTES => {
                            art.push((a, base64::engine::general_purpose::STANDARD.encode(b)));
                        }
                        Ok(_) => {}
                        Err(e @ Error::Network(_)) => unreachable = Some(e),
                        Err(e) => eprintln!("[jellyfin] no picture for {}: {e}", a.item),
                    }
                }
                let more = art.is_empty()
                    || to
                        .send(ArtBatch {
                            folder: folder.clone(),
                            art,
                        })
                        .is_ok();
                if let Some(e) = unreachable {
                    eprintln!("[jellyfin] pictures stopped, the server is out of reach: {e}");
                    return;
                }
                if !more {
                    return;
                }
            }
        }))
    }
    const RESUME_LIMIT: u32 = 50;

    fn http(j: &Jelly) -> std::result::Result<reqwest::Client, Error> {
        if let Some(h) = &j.http {
            return Ok(h.clone());
        }
        crate::http::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| Error::network(&e))
    }

    /// Where GStreamer plays `remote` from: the relay, which speaks the
    /// TLS the bundled GStreamer cannot, else `remote` itself.
    pub async fn local(j: &mut Jelly, remote: &str) -> String {
        let Ok(server) = Server::parse(&j.stored.server) else {
            return remote.to_owned();
        };
        if j.relay.is_none() {
            match super::relay::Relay::start(super::new_device_id()).await {
                Ok(r) => j.relay = Some(r),
                Err(e) => {
                    eprintln!("[jellyfin] no relay, GStreamer fetches the server itself: {e}");
                    return remote.to_owned();
                }
            }
        }
        j.relay
            .as_ref()
            .and_then(|r| r.local(&server, remote))
            .unwrap_or_else(|| remote.to_owned())
    }

    fn client(j: &mut Jelly, server: &str) -> std::result::Result<Client, Error> {
        let server = Server::parse(server)?;
        let h = http(j)?;
        j.http = Some(h.clone());
        Ok(Client::new(h, server))
    }

    pub async fn sign_in(
        j: &mut Jelly,
        server: &str,
        device: Device,
        user: &str,
        password: &str,
    ) -> std::result::Result<Auth, Error> {
        if user.trim().is_empty() {
            return Err(Error::Parse("no user name set".into()));
        }
        client(j, server)?
            .sign_in(device, user.trim(), password)
            .await
    }

    pub async fn sign_out(j: &mut Jelly, auth: &Auth) -> std::result::Result<(), Error> {
        let server = j.stored.server.clone();
        client(j, &server)?.sign_out(auth).await
    }

    fn signed(j: &mut Jelly) -> std::result::Result<Client, Error> {
        let server = j.stored.server.clone();
        client(j, &server)
    }

    pub async fn views(j: &mut Jelly, auth: &Auth) -> std::result::Result<Items, Error> {
        signed(j)?.views(auth).await
    }

    pub async fn children(
        j: &mut Jelly,
        auth: &Auth,
        id: &str,
    ) -> std::result::Result<Items, Error> {
        signed(j)?.children(auth, id, 0, PAGE).await
    }

    pub async fn resume(j: &mut Jelly, auth: &Auth) -> std::result::Result<Items, Error> {
        signed(j)?.resume(auth, RESUME_LIMIT).await
    }

    pub async fn item(j: &mut Jelly, auth: &Auth, id: &str) -> std::result::Result<Item, Error> {
        signed(j)?.item(auth, id).await
    }

    pub async fn playback(
        j: &mut Jelly,
        auth: &Auth,
        id: &str,
        tracks: Tracks,
    ) -> std::result::Result<Stream, Error> {
        signed(j)?
            .playback(auth, id, &Profile::default(), 0, tracks)
            .await
    }

    #[derive(Debug, Clone, Copy)]
    pub enum Report {
        Playing,
        Progress { paused: bool },
        Stopped,
    }

    /// Reports go out on their own task: a slow server never holds the player.
    pub fn report(j: &mut Jelly, auth: Auth, s: Session, at_ms: u32, what: Report) {
        let Ok(c) = signed(j) else { return };
        let at = u64::from(at_ms);
        tokio::spawn(async move {
            let (item, ps) = (s.item.as_str(), s.play_session.as_str());
            let sent = match what {
                Report::Playing => c.playing(&auth, item, ps, at).await,
                Report::Progress { paused } => c.progress(&auth, item, ps, at, paused).await,
                Report::Stopped => c.stopped(&auth, item, ps, at).await,
            };
            if let Err(e) = sent {
                eprintln!("[jellyfin] {what:?} report not sent: {e}");
            }
        });
    }
}

#[cfg(not(feature = "net"))]
mod net {
    use livi_jellyfin::{Auth, Device, Error, Item, Items, Stream};

    use super::{ArtAsk, ArtBatch, Jelly, Session};

    pub fn fetch_art(
        _: &mut Jelly,
        _: Auth,
        _: Vec<ArtAsk>,
        _: String,
        _: tokio::sync::mpsc::UnboundedSender<ArtBatch>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        None
    }

    pub async fn local(_: &mut Jelly, remote: &str) -> String {
        remote.to_owned()
    }

    fn off<T>() -> std::result::Result<T, Error> {
        Err(Error::Network("this build has no network support".into()))
    }

    pub async fn sign_in(
        _: &mut Jelly,
        _: &str,
        _: Device,
        _: &str,
        _: &str,
    ) -> std::result::Result<Auth, Error> {
        off()
    }

    pub async fn sign_out(_: &mut Jelly, _: &Auth) -> std::result::Result<(), Error> {
        off()
    }

    pub async fn views(_: &mut Jelly, _: &Auth) -> std::result::Result<Items, Error> {
        off()
    }

    pub async fn children(_: &mut Jelly, _: &Auth, _: &str) -> std::result::Result<Items, Error> {
        off()
    }

    pub async fn resume(_: &mut Jelly, _: &Auth) -> std::result::Result<Items, Error> {
        off()
    }

    pub async fn item(_: &mut Jelly, _: &Auth, _: &str) -> std::result::Result<Item, Error> {
        off()
    }

    pub async fn playback(
        _: &mut Jelly,
        _: &Auth,
        _: &str,
        _: livi_jellyfin::Tracks,
    ) -> std::result::Result<Stream, Error> {
        off()
    }

    #[derive(Debug, Clone, Copy)]
    pub enum Report {
        Playing,
        Progress {
            #[allow(dead_code)]
            paused: bool,
        },
        Stopped,
    }

    pub fn report(_: &mut Jelly, _: Auth, _: Session, _: u32, _: Report) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    fn item(id: &str, name: &str, folder: bool) -> livi_jellyfin::Item {
        livi_jellyfin::Item {
            id: id.into(),
            name: name.into(),
            is_folder: folder,
            media_type: (!folder).then(|| "Video".into()),
            ..Default::default()
        }
    }

    /// Against a real server: `JF_SERVER`, `JF_USER` and `JF_PASSWORD` set,
    /// `cargo test -p livi-core --lib jellyfin::tests::live -- --ignored --nocapture`.
    /// Always signs out at the end, which revokes the token it got.
    #[cfg(feature = "net")]
    #[tokio::test]
    #[ignore = "needs a Jellyfin server and an account"]
    async fn live() {
        let dir = std::env::temp_dir().join(format!("livi-jf-live-{}", std::process::id()));
        let mut j = live_sign_in(&dir).await;
        let walked = live_walk(&mut j).await;
        j.sign_out().await;
        assert!(!j.view.signed_in);
        let _ = std::fs::remove_dir_all(dir);
        if let Err(e) = walked {
            panic!("{e}");
        }
    }

    #[cfg(feature = "net")]
    async fn live_sign_in(dir: &Path) -> Jelly {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let (server, user, password) = (var("JF_SERVER"), var("JF_USER"), var("JF_PASSWORD"));
        let mut j = Jelly::load(dir);
        j.named("LIVI test");
        j.sign_in(&server, &user, &password).await;
        assert!(j.view.signed_in, "sign-in failed: {:?}", j.view.error);
        println!("signed in as {}", j.view.user);
        j
    }

    #[cfg(feature = "net")]
    async fn live_walk(j: &mut Jelly) -> Result<()> {
        let top = j.folder(JELLYFIN_ROOT).await?;
        for e in &top.entries {
            println!("top: {} -> {}", e.name, e.path);
        }
        let mut at = top
            .entries
            .get(1)
            .or(top.entries.first())
            .ok_or("no library")?
            .path
            .clone();
        let mut video = None;
        for _ in 0..6 {
            let f = j.folder(&at).await?;
            println!(
                "{} ({} entries, parent {:?})",
                f.name,
                f.entries.len(),
                f.parent
            );
            if let Some(v) = f.entries.iter().find(|e| e.video) {
                video = Some(v.path.clone());
                break;
            }
            match f.entries.iter().find(|e| e.folder) {
                Some(next) => at = next.path.clone(),
                None => break,
            }
        }
        let video = video.ok_or("no video within six folders")?;
        let asks = j.art_for_folder();
        println!("{} pictures to fetch", asks.len());
        let (to, mut got) = tokio::sync::mpsc::unbounded_channel();
        if let Some(task) = j.fetch_art(asks.into_iter().take(3).collect(), at.clone(), to) {
            task.await.map_err(|e| e.to_string())?;
            let batch = got.try_recv().map_err(|_| "no picture came back")?;
            for (ask, b64) in &batch.art {
                use base64::Engine;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| e.to_string())?;
                println!("picture of {}: {} bytes", ask.path, bytes.len());
                if !bytes.starts_with(&[0xff, 0xd8]) {
                    return Err(format!("{} is not a JPEG", ask.path));
                }
            }
        }
        let (queue, here) = j.queue(&video).await?;
        let v = queue[here].clone();
        println!(
            "queue of {}, playing {}: {} (id {})",
            queue.len(),
            here,
            v.name,
            v.id
        );
        let url = j.stream(&v).await?;
        println!("stream: {}", redact(&url));
        // With subtitles off the server still writes `SubtitleMethod=Encode`
        // (its default), but no `SubtitleStreamIndex`, so nothing is burned in.
        let burned = url
            .split(['?', '&'])
            .filter_map(|p| p.split_once('='))
            .any(|(k, v)| k.eq_ignore_ascii_case("SubtitleStreamIndex") && v != "-1");
        if burned {
            return Err("subtitles were asked off but the server burns one in".into());
        }
        let audio: Vec<_> = j.view.audio.iter().map(|t| (t.index, t.on)).collect();
        let subs: Vec<_> = j.view.subtitles.iter().map(|t| t.index).collect();
        println!("audio tracks {audio:?}, subtitle tracks {subs:?}");
        if audio.is_empty() {
            return Err("the stream lists no audio tracks for the picker".into());
        }
        let other = audio.iter().find(|(_, on)| !on).map(|(i, _)| *i);
        if let (Some(a), Some(&sub)) = (other.or(audio.first().map(|t| t.0)), subs.first()) {
            j.choose(Some(a), Some(sub));
            let url = j.stream(&v).await?;
            let has = |k: &str, want: u32| {
                url.split(['?', '&'])
                    .filter_map(|p| p.split_once('='))
                    .any(|(key, val)| key.eq_ignore_ascii_case(k) && val == want.to_string())
            };
            println!("picked audio {a} and subtitle {sub}");
            if !has("AudioStreamIndex", a) || !has("SubtitleStreamIndex", sub) {
                return Err("the server did not take the picked tracks".into());
            }
            let marked = |l: &[state::TrackOption], i: u32| l.iter().any(|t| t.on && t.index == i);
            if !marked(&j.view.audio, a) || !marked(&j.view.subtitles, sub) {
                return Err("the pickers do not mark the picked tracks".into());
            }
        }
        j.started(0);
        j.stopped(1_000);
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        Ok(())
    }

    fn track(index: u32, kind: &str, language: &str, forced: bool) -> livi_jellyfin::MediaTrack {
        livi_jellyfin::MediaTrack {
            index,
            kind: kind.into(),
            language: Some(language.into()),
            is_forced: forced,
            ..Default::default()
        }
    }

    #[test]
    fn remembered_languages_pick_the_tracks_of_the_next_video() {
        let tracks = [
            track(1, "Audio", "jpn", false),
            track(2, "Audio", "eng", false),
            track(3, "Subtitle", "eng", true),
            track(4, "Subtitle", "eng", false),
            track(5, "Subtitle", "ita", false),
        ];
        let p = |audio: Option<&str>, subtitles: Option<&str>| Prefs {
            audio: audio.map(Into::into),
            subtitles: subtitles.map(Into::into),
        };
        let pick = |prefs: Prefs| {
            let t = preferred(&tracks, &prefs);
            (t.audio, t.subtitle)
        };
        assert_eq!(
            pick(p(None, None)),
            (None, None),
            "server's audio, no subtitles"
        );
        assert_eq!(pick(p(Some("ENG"), None)), (Some(2), None));
        assert_eq!(
            pick(p(Some("jpn"), Some("eng"))),
            (Some(1), Some(4)),
            "full subtitles over forced"
        );
        assert_eq!(
            pick(p(Some("fra"), Some("deu"))),
            (None, None),
            "missing languages fall back"
        );
        let forced_only = [track(7, "Subtitle", "eng", true)];
        assert_eq!(
            preferred(&forced_only, &p(None, Some("eng"))).subtitle,
            Some(7)
        );
    }

    #[test]
    fn a_choice_marks_the_tracks_and_is_remembered() {
        let dir = std::env::temp_dir().join(format!("livi-jf-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut j = Jelly::load(&dir);
        assert!(!j.choose(Some(1), None), "nothing plays");
        j.session = Some(Session {
            item: "film".into(),
            play_session: "ps".into(),
            reported_ms: 0,
            tracks: vec![
                track(1, "Audio", "jpn", false),
                track(2, "Audio", "eng", false),
                track(4, "Subtitle", "eng", false),
            ],
            chosen: livi_jellyfin::Tracks {
                audio: Some(1),
                subtitle: None,
            },
        });
        j.show_tracks();
        assert_eq!(j.view.audio.len(), 2);
        assert!(j.view.audio[0].on && !j.view.audio[1].on);
        assert_eq!(j.view.subtitles.len(), 1);
        assert!(!j.view.subtitles[0].on);
        assert!(j.choose(Some(2), Some(4)));
        assert_eq!(
            j.pick,
            Some((
                "film".into(),
                livi_jellyfin::Tracks {
                    audio: Some(2),
                    subtitle: Some(4)
                }
            ))
        );
        let again = Jelly::load(&dir);
        assert_eq!(again.stored.prefs.audio.as_deref(), Some("eng"));
        assert_eq!(again.stored.prefs.subtitles.as_deref(), Some("eng"));
        j.choose(Some(2), None);
        assert_eq!(
            Jelly::load(&dir).stored.prefs.subtitles,
            None,
            "off is remembered"
        );
        j.stopped(0);
        assert!(j.view.audio.is_empty() && j.view.subtitles.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn paths_name_the_top_folders_and_videos() {
        assert_eq!(spot("jellyfin:"), Some(Spot::Top));
        assert_eq!(spot("jellyfin:/"), Some(Spot::Top));
        assert_eq!(
            spot("jellyfin:/lib1/show-2"),
            Some(Spot::Folder(ids(&["lib1", "show-2"])))
        );
        assert_eq!(
            spot("jellyfin:/lib1/@ep9"),
            Some(Spot::Item {
                trail: ids(&["lib1"]),
                id: "ep9".into()
            })
        );
        let trail = ids(&["a", "b"]);
        assert_eq!(
            spot(&folder_path(&trail)),
            Some(Spot::Folder(trail.clone()))
        );
        assert_eq!(
            spot(&item_path(&trail, "c")),
            Some(Spot::Item {
                trail,
                id: "c".into()
            })
        );
    }

    #[test]
    fn odd_paths_are_refused() {
        for bad in [
            "/media/usb/a.mp4",
            "jellyfin:lib",
            "jellyfin:/@ep",
            "jellyfin:/a//b",
            "jellyfin:/a/@b/c",
            "jellyfin:/../etc",
            "jellyfin:/a/b?x=1",
            "jellyfin:/a/@",
        ] {
            assert_eq!(spot(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_folder_lists_its_folders_and_videos_with_the_trail() {
        let trail = ids(&["lib", "show"]);
        let mut book = item("b1", "A book", false);
        book.media_type = Some("Book".into());
        let list = entries(
            &trail,
            &[
                item("s1", "Season 1", true),
                item("e1", "Pilot", false),
                book,
            ],
        );
        assert_eq!(list.len(), 2, "the book is left out");
        assert_eq!(list[0].path, "jellyfin:/lib/show/s1");
        assert!(list[0].folder && !list[0].video);
        assert_eq!(list[1].path, "jellyfin:/lib/show/@e1");
        assert!(list[1].video && !list[1].folder);
        assert_eq!(parent_of(&trail), "jellyfin:/lib");
        assert_eq!(parent_of(&ids(&["lib"])), "jellyfin:");
    }

    #[test]
    fn the_top_starts_with_continue_watching_and_skips_music() {
        let mut music = item("m", "Music", true);
        music.collection_type = Some("music".into());
        let mut films = item("f", "Films", true);
        films.collection_type = Some("movies".into());
        let t = top(&[music, films]);
        let names: Vec<_> = t.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, [RESUME_NAME, "Films"]);
        assert_eq!(t.entries[0].path, "jellyfin:/resume");
        assert_eq!(t.parent, None);
    }

    #[test]
    fn continue_watching_names_the_series() {
        let mut ep = item("e", "Pilot", false);
        ep.kind = "Episode".into();
        ep.series_name = Some("Show".into());
        ep.parent_index_number = Some(1);
        ep.index_number = Some(1);
        let list = entries(&ids(&[RESUME]), &[ep]);
        assert_eq!(list[0].name, "Show \u{b7} S1E1 \u{b7} Pilot");
        assert_eq!(list[0].path, "jellyfin:/resume/@e");
    }

    #[test]
    fn the_account_is_private_and_keeps_its_device_id_after_sign_out() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("livi-jf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut j = Jelly::load(&dir);
        let id = j.stored.device_id.clone();
        assert_eq!(id.len(), 32);
        assert!(!j.view.signed_in);
        j.stored = Stored {
            device_id: id.clone(),
            server: "https://jf.example".into(),
            user_id: "u".into(),
            user_name: "Mattia".into(),
            token: "t0ken".into(),
            prefs: Prefs::default(),
        };
        j.stored.save(&j.file);
        let mode = std::fs::metadata(dir.join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let again = Jelly::load(&dir);
        assert!(again.view.signed_in);
        assert_eq!(again.view.user, "Mattia");
        assert!(
            !serde_json::to_string(&again.view)
                .unwrap()
                .contains("t0ken")
        );
        let mut j = again;
        j.forget(None);
        let after = Jelly::load(&dir);
        assert!(!after.view.signed_in);
        assert_eq!(after.stored.device_id, id);
        assert!(after.stored.token.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_token_signs_out_with_a_reason() {
        let dir = std::env::temp_dir().join(format!("livi-jf-401-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut j = Jelly::load(&dir);
        j.stored.server = "https://jf.example".into();
        j.stored.user_id = "u".into();
        j.stored.token = "t".into();
        let r: Result<()> = j.check(Err(livi_jellyfin::Error::Unauthorized));
        assert!(r.is_err());
        assert!(!j.view.signed_in);
        assert!(j.view.error.is_some());
        let r: Result<()> = j.check(Err(livi_jellyfin::Error::Network(
            "x?api_key=secret down".into(),
        )));
        assert!(r.unwrap_err().contains("api_key=***"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failure_says_what_to_do_and_keeps_the_cause() {
        use livi_jellyfin::Error;
        let server = "https://jf.example.com:8920/jellyfin";
        let net = explain(&Error::Network("tcp connect error".into()), server);
        assert!(net.starts_with("Cannot reach the Jellyfin server at jf.example.com."));
        assert!(net.contains("hotspot"));
        assert!(net.ends_with("(tcp connect error)"));
        let down = explain(&Error::Status(503), server);
        assert!(down.contains("HTTP 503") && down.contains("later"));
        assert!(explain(&Error::Status(404), server).contains("Go back"));
        assert!(explain(&Error::BadServer("x".into()), server).contains("Settings, General"));
        assert!(explain(&Error::Unauthorized, server).contains("Sign in to Jellyfin"));
    }

    #[test]
    fn a_failure_never_shows_a_token() {
        let e = livi_jellyfin::Error::Network(
            "error for http://h/Videos/1/main.m3u8?api_key=s3cret".into(),
        );
        let said = explain(&e, "http://h");
        assert!(!said.contains("s3cret"), "{said}");
    }

    #[test]
    fn up_from_a_folder_is_its_trail_without_the_last_id() {
        assert_eq!(parent_path("jellyfin:"), None);
        assert_eq!(parent_path("jellyfin:/a"), Some("jellyfin:".into()));
        assert_eq!(parent_path("jellyfin:/a/b"), Some("jellyfin:/a".into()));
        assert_eq!(parent_path("jellyfin:/a/@v"), Some("jellyfin:/a".into()));
        assert_eq!(parent_path("/media/usb"), None);
    }

    fn pictured(id: &str, folder: bool, tag: Option<&str>) -> livi_jellyfin::Item {
        let mut i = item(id, id, folder);
        if let Some(t) = tag {
            i.image_tags.insert("Primary".into(), t.into());
        }
        i
    }

    #[test]
    fn each_listed_entry_asks_for_its_own_picture() {
        let trail = ids(&["lib"]);
        let mut book = pictured("book", false, Some("tb"));
        book.media_type = Some("Book".into());
        let items = [
            pictured("show", true, Some("t1")),
            book,
            pictured("film", false, None),
            pictured("clip", false, Some("t3")),
        ];
        let shown = entries(&trail, &items);
        let listed_items: Vec<_> = items.iter().filter(|i| listed(i)).collect();
        let asks = art_asks(&shown, &listed_items);
        assert_eq!(
            asks,
            [
                ArtAsk {
                    path: "jellyfin:/lib/show".into(),
                    item: "show".into(),
                    tag: "t1".into(),
                },
                ArtAsk {
                    path: "jellyfin:/lib/@clip".into(),
                    item: "clip".into(),
                    tag: "t3".into(),
                },
            ],
            "the book is not listed, so its picture cannot land on the next entry"
        );
    }

    #[test]
    fn pictures_come_from_the_cache_and_the_oldest_go() {
        let dir = std::env::temp_dir().join(format!("livi-jf-art-{}", std::process::id()));
        let mut j = Jelly::load(&dir);
        let ask = |n: usize| ArtAsk {
            path: format!("jellyfin:/l/@v{n}"),
            item: format!("v{n}"),
            tag: "t".into(),
        };
        j.asks = vec![ask(0), ask(1)];
        assert_eq!(j.art_for_folder(), [ask(0), ask(1)], "nothing fetched yet");
        j.art_fetched(ask(0), "AAA".into(), true);
        assert_eq!(
            j.view.art.get("jellyfin:/l/@v0").map(String::as_str),
            Some("AAA")
        );
        j.art_fetched(ask(1), "BBB".into(), false);
        assert!(
            !j.view.art.contains_key("jellyfin:/l/@v1"),
            "its folder is gone"
        );

        j.asks = vec![ask(0), ask(1), ask(2)];
        assert_eq!(j.art_for_folder(), [ask(2)], "two were fetched before");
        assert_eq!(j.view.art.len(), 2);

        for n in 3..(ART_KEEP + 3) {
            j.art_fetched(ask(n), "C".into(), false);
        }
        j.asks = vec![ask(0)];
        assert_eq!(j.art_for_folder(), [ask(0)], "the oldest was let go");
        assert_eq!(j.art.len(), ART_KEEP);
        let _ = std::fs::remove_dir_all(dir);
    }
}
