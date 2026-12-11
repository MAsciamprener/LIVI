// SPDX-FileCopyrightText: 2025-2026 Lasse Heitgres
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use livi_core_proto::message::{MediaControl, Secret};
use livi_core_proto::state::{
    self, Entry, Files, Folder, JELLYFIN_ROOT, MediaCaps, NowPlaying, State, VolumeKind,
    is_jellyfin,
};
use livi_media::output::{AudioCodec, Output, OutputEvent};
use livi_media::planes::VideoPlane;
use livi_output_proto::audio::FileTags;
use livi_output_proto::{PLANE_VIDEO, UrlStatus};
use tokio::sync::{broadcast, mpsc};

use crate::hub::Hub;
use crate::jellyfin::{ArtBatch, Jelly, Video};
use crate::media::{self, Command, Commands, Kind, Router};
use crate::queue::Queue;
use crate::radio::audio::{Audio, Format};

const FORMAT: Format = Format {
    codec: AudioCodec::PcmLe,
    key: [0; 32],
    rate: 48_000,
    channels: 2,
};

const RESTART_MS: u32 = 3000;
const STILL_WAITS: u8 = 4;

#[derive(Debug, Clone, PartialEq)]
pub enum FilesAsk {
    Open(String),
    Play(String),
    Resume,
    Pause,
    Stop,
    Close,
    Next,
    Prev,
    Seek(u32),
    Shuffle,
    Repeat,
    Duck {
        level: f64,
        ramp_ms: u32,
    },
    JellyfinSignIn(Secret),
    JellyfinSignOut,
    JellyfinTracks {
        audio: Option<u32>,
        subtitle: Option<u32>,
    },
}

pub type FilesAsks = mpsc::UnboundedReceiver<FilesAsk>;

fn from_command(cmd: Command, playing: bool) -> FilesAsk {
    match cmd {
        Command::Media(MediaControl::Pause) => FilesAsk::Pause,
        Command::Media(MediaControl::PlayPause) if playing => FilesAsk::Pause,
        Command::Media(MediaControl::PlayPause | MediaControl::Play) => FilesAsk::Resume,
        Command::Media(MediaControl::Next) => FilesAsk::Next,
        Command::Media(MediaControl::Prev) => FilesAsk::Prev,
        Command::Stop => FilesAsk::Stop,
        Command::Duck { level, ramp_ms } => FilesAsk::Duck { level, ramp_ms },
    }
}

fn roots(s: &State) -> Vec<(PathBuf, VolumeKind)> {
    s.library
        .volumes
        .iter()
        .filter(|v| matches!(v.kind, VolumeKind::Local | VolumeKind::Removable))
        .filter_map(|v| Some((std::fs::canonicalize(&v.path).ok()?, v.kind)))
        .collect()
}

fn root_of(path: &Path, roots: &[(PathBuf, VolumeKind)]) -> Option<(PathBuf, VolumeKind)> {
    roots.iter().find(|(r, _)| path.starts_with(r)).cloned()
}

fn hidden(name: &str) -> bool {
    name.starts_with('.')
}

fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            url.push(char::from(b));
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

/// One entry of the play queue: a file on a volume or a Jellyfin video.
#[derive(Debug, Clone, PartialEq)]
enum Track {
    Disk(PathBuf),
    Jellyfin(Video),
}

impl Track {
    /// What `Files.file` and `NowPlaying.item` carry: a disk path or a `jellyfin:` path.
    fn key(&self) -> String {
        match self {
            Track::Disk(p) => p.to_string_lossy().into_owned(),
            Track::Jellyfin(v) => v.path.clone(),
        }
    }

    fn stem(&self) -> String {
        match self {
            Track::Disk(p) => p
                .file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            Track::Jellyfin(v) => v.name.clone(),
        }
    }

    fn disk(&self) -> Option<&Path> {
        match self {
            Track::Disk(p) => Some(p),
            Track::Jellyfin(_) => None,
        }
    }
}

fn by_name(a: &Entry, b: &Entry) -> std::cmp::Ordering {
    b.folder
        .cmp(&a.folder)
        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
}

fn list(dir: &Path) -> Vec<Entry> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Entry> = read
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let kind = e.file_type().ok()?;
            let path = e.path();
            let folder = kind.is_dir();
            (!hidden(&name) && (folder || (kind.is_file() && crate::library::playable(&path))))
                .then(|| Entry {
                    name,
                    video: crate::library::watchable(&path),
                    path: path.to_string_lossy().into_owned(),
                    folder,
                })
        })
        .collect();
    out.sort_by(by_name);
    out
}

fn tracks(dir: &Path) -> Vec<PathBuf> {
    list(dir)
        .into_iter()
        .filter(|e| !e.folder)
        .map(|e| PathBuf::from(e.path))
        .collect()
}

fn folder(path: &str, s: &State) -> Option<Folder> {
    let roots = roots(s);
    let locals: Vec<_> = roots
        .iter()
        .filter(|(_, k)| *k == VolumeKind::Local)
        .collect();
    if path.is_empty() {
        let mut entries: Vec<Entry> = locals
            .iter()
            .map(|(r, _)| Entry {
                name: crate::library::name(r),
                path: r.to_string_lossy().into_owned(),
                folder: true,
                video: false,
            })
            .collect();
        entries.sort_by(by_name);
        return Some(Folder {
            entries,
            ..Folder::default()
        });
    }
    let dir = std::fs::canonicalize(path).ok()?;
    let (root, kind) = root_of(&dir, &roots)?;
    let parent = if dir == root {
        (kind == VolumeKind::Local && locals.len() > 1).then(String::new)
    } else {
        dir.parent().map(|p| p.to_string_lossy().into_owned())
    };
    Some(Folder {
        path: dir.to_string_lossy().into_owned(),
        name: crate::library::name(&dir),
        parent,
        entries: list(&dir),
        error: None,
    })
}

#[derive(Default)]
struct Heard {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    artwork: Option<String>,
}

impl Heard {
    fn take(&mut self, t: FileTags) {
        self.title = t.title.or(self.title.take());
        self.artist = t.artist.or(self.artist.take());
        self.album = t.album.or(self.album.take());
        if let Some(image) = t.image {
            self.artwork = Some(base64::engine::general_purpose::STANDARD.encode(image));
        }
    }
}

struct Player {
    hub: Arc<Hub>,
    router: Arc<Router>,
    gst: Output,
    audio: Audio,
    plane: Arc<VideoPlane>,
    video: Option<u64>,
    closing: Option<u8>,
    files: Vec<Track>,
    jelly: Jelly,
    queue: Queue,
    removable: bool,
    pos_ms: u32,
    duration_ms: u32,
    playing: bool,
    active: bool,
    opened: bool,
    failed: usize,
    heard: Heard,
    folder: Option<Folder>,
    resume: Option<NowPlaying>,
    wants: bool,
    /// The gain last sent to the video player, so a config change that
    /// leaves it alone sends nothing.
    gain: Option<f64>,
    /// Fetches the shown Jellyfin folder's pictures; aborted when it goes.
    art: Option<tokio::task::JoinHandle<()>>,
    art_to: mpsc::UnboundedSender<ArtBatch>,
}

/// The video player's gain: the Video Volume setting, ducked like music.
fn video_gain(s: &State, duck: f64) -> f64 {
    let set = s.config.video_volume;
    let set = if set.is_finite() {
        set.clamp(0.0, 3.0)
    } else {
        1.0
    };
    set * duck.clamp(0.0, 1.0)
}

impl Player {
    fn file(&self) -> Option<&Track> {
        self.files.get(self.queue.current()?)
    }

    fn on_jellyfin(&self) -> bool {
        matches!(self.file(), Some(Track::Jellyfin(_)))
    }

    fn title(&self) -> String {
        self.heard
            .title
            .clone()
            .unwrap_or_else(|| self.file().map(Track::stem).unwrap_or_default())
    }

    fn now(&self) -> Option<NowPlaying> {
        self.active.then(|| NowPlaying {
            title: Some(self.title()),
            artist: self.heard.artist.clone(),
            album: self.heard.album.clone(),
            artwork: self.heard.artwork.clone(),
            duration_ms: Some(f64::from(self.duration_ms)),
            elapsed_ms: Some(f64::from(self.pos_ms)),
            playing: Some(self.playing),
            item: self.file().map(Track::key),
            player: Some(state::Player::Files),
            shuffle: Some(self.queue.shuffle),
            repeat: Some(self.queue.repeat),
            can: MediaCaps::ALL,
            ..Default::default()
        })
    }

    fn show(&self) {
        let files = Files {
            active: self.active,
            playing: self.playing,
            file: self.file().map(Track::key),
            track: self.queue.current().map_or(0, |t| t as u32 + 1),
            tracks: self.files.len() as u32,
            title: self.title(),
            artist: self.heard.artist.clone().unwrap_or_default(),
            album: self.heard.album.clone().unwrap_or_default(),
            elapsed_ms: self.pos_ms,
            duration_ms: self.duration_ms,
            shuffle: self.queue.shuffle,
            repeat: self.queue.repeat,
            removable: self.removable,
            folder: self.folder.clone(),
            video: self.video.is_some(),
        };
        let jellyfin = self.jelly.view.clone();
        self.hub.update(|s| {
            s.files = files;
            s.jellyfin = jellyfin;
        });
        self.router.report(Kind::Files, self.now());
    }

    async fn open(&mut self, path: &str, s: &State) {
        if is_jellyfin(path) {
            return self.open_jellyfin(path).await;
        }
        self.stop_art();
        self.folder = folder(path, s);
        self.show();
    }

    fn stop_art(&mut self) {
        if let Some(task) = self.art.take() {
            task.abort();
        }
        self.jelly.art_clear();
    }

    /// Shows the pictures of the Jellyfin folder just read: those fetched
    /// before at once, the others as they arrive.
    fn start_art(&mut self, folder: &str) {
        self.stop_art();
        let missing = self.jelly.art_for_folder();
        self.art = self
            .jelly
            .fetch_art(missing, folder.to_owned(), self.art_to.clone());
    }

    fn art_arrived(&mut self, batch: ArtBatch) {
        let shown = self.folder.as_ref().is_some_and(|f| f.path == batch.folder);
        for (ask, b64) in batch.art {
            self.jelly.art_fetched(ask, b64, shown);
        }
        if shown {
            self.show();
        }
    }

    async fn open_jellyfin(&mut self, path: &str) {
        self.jelly.busy();
        self.show();
        self.folder = Some(match self.jelly.folder(path).await {
            Ok(f) => {
                self.start_art(&f.path);
                f
            }
            Err(e) => {
                self.stop_art();
                eprintln!("[files] jellyfin: {path}: {e}");
                let name = self
                    .folder
                    .as_ref()
                    .and_then(|f| f.entries.iter().find(|x| x.path == path))
                    .map_or_else(|| "Jellyfin".into(), |x| x.name.clone());
                Folder {
                    path: path.to_owned(),
                    name,
                    parent: crate::jellyfin::parent_path(path),
                    entries: Vec::new(),
                    error: Some(e),
                }
            }
        });
        self.jelly.view.busy = false;
        self.show();
    }

    /// Shows why a Jellyfin video did not start, over the folder it was
    /// picked from; the entries stay, so another can be picked.
    fn jellyfin_failed(&mut self, error: String) {
        match self.folder.as_mut() {
            Some(f) if is_jellyfin(&f.path) => f.error = Some(error),
            _ => {
                self.folder = Some(Folder {
                    path: JELLYFIN_ROOT.into(),
                    name: "Jellyfin".into(),
                    parent: None,
                    entries: Vec::new(),
                    error: Some(error),
                });
            }
        }
    }

    fn jellyfin_fine(&mut self) {
        if let Some(f) = self.folder.as_mut().filter(|f| is_jellyfin(&f.path)) {
            f.error = None;
        }
    }

    async fn play_jellyfin(&mut self, path: &str, s: &State) {
        self.jelly.busy();
        self.show();
        let queued = self.jelly.queue(path).await;
        self.jelly.view.busy = false;
        let (videos, at) = match queued {
            Ok(q) => q,
            Err(e) => {
                eprintln!("[files] jellyfin: {path}: {e}");
                self.jellyfin_failed(e);
                return self.show();
            }
        };
        let from = videos[at].resume_ms;
        self.jelly.stopped(self.pos_ms);
        self.queue.load(videos.len(), at);
        self.files = videos.into_iter().map(Track::Jellyfin).collect();
        self.removable = false;
        self.failed = 0;
        self.go_from(from, s).await;
    }

    async fn sign_in(&mut self, password: Secret, s: &State) {
        self.jelly.busy();
        self.show();
        let c = &s.config;
        self.jelly
            .sign_in(&c.jellyfin_server, &c.jellyfin_user, &password.0)
            .await;
        self.show();
    }

    /// New tracks need a new stream from the server; it starts where the
    /// old one was, and plays even if the old one was paused.
    async fn tracks(&mut self, audio: Option<u32>, subtitle: Option<u32>, s: &State) {
        if !self.on_jellyfin() || !self.jelly.choose(audio, subtitle) {
            return;
        }
        self.start(s).await;
    }

    async fn sign_out(&mut self) {
        if self.on_jellyfin() {
            self.stop();
            self.files.clear();
            self.queue.clear();
            self.heard = Heard::default();
        }
        if self.folder.as_ref().is_some_and(|f| is_jellyfin(&f.path)) {
            self.folder = None;
            self.stop_art();
        }
        self.jelly.busy();
        self.show();
        self.jelly.sign_out().await;
        self.show();
    }

    async fn play(&mut self, path: &str, s: &State) {
        self.resume = None;
        if is_jellyfin(path) {
            return self.play_jellyfin(path, s).await;
        }
        let Ok(file) = std::fs::canonicalize(path) else {
            return;
        };
        if let Some((_, kind)) = root_of(&file, &roots(s))
            && self.load(&file, kind)
        {
            self.go(s).await;
        }
    }

    fn load(&mut self, file: &Path, kind: VolumeKind) -> bool {
        let files = file.parent().map(tracks).unwrap_or_default();
        let Some(at) = files.iter().position(|f| f == file) else {
            return false;
        };
        self.queue.load(files.len(), at);
        self.files = files.into_iter().map(Track::Disk).collect();
        self.removable = kind == VolumeKind::Removable;
        self.failed = 0;
        true
    }

    async fn pick_up(&mut self, s: &State) {
        let Some(file) = self
            .resume
            .as_ref()
            .and_then(|r| r.item.clone())
            .map(PathBuf::from)
        else {
            return;
        };
        if is_jellyfin(&file.to_string_lossy()) {
            self.resume = None;
            return;
        }
        if !self.router.waits_for(Kind::Files) {
            self.resume = None;
            return;
        }
        let Some((_, kind)) = root_of(&file, &roots(s)) else {
            return;
        };
        if !self.load(&file, kind) {
            return;
        }
        let Some(r) = self.resume.take() else { return };
        self.pos_ms = r.elapsed_ms.unwrap_or(0.0).max(0.0) as u32;
        self.duration_ms = r.duration_ms.unwrap_or(0.0).max(0.0) as u32;
        self.heard = Heard {
            title: r.title,
            artist: r.artist,
            album: r.album,
            artwork: r.artwork,
        };
        self.folder = folder(&file.to_string_lossy(), s);
        self.active = true;
        println!(
            "[files] picks up {} at {} s",
            file.display(),
            self.pos_ms / 1000
        );
        if r.playing == Some(true) || std::mem::take(&mut self.wants) {
            self.start(s).await;
        } else {
            self.show();
        }
    }

    async fn go(&mut self, s: &State) {
        self.go_from(0, s).await;
    }

    async fn go_from(&mut self, from_ms: u32, s: &State) {
        self.jelly.stopped(self.pos_ms);
        self.pos_ms = from_ms;
        self.duration_ms = 0;
        self.heard = Heard::default();
        self.start(s).await;
    }

    async fn start(&mut self, s: &State) {
        let Some(track) = self.file().cloned() else {
            return;
        };
        self.router.started(Kind::Files);
        let file = match track {
            Track::Jellyfin(v) => return self.stream(&v, s).await,
            Track::Disk(file) => file,
        };
        if crate::library::watchable(&file) {
            return self.watch(&file_url(&file), s);
        }
        self.leave_plane();
        if self.audio.stream.is_none() {
            self.audio.open(&self.gst, s, FORMAT).await;
        }
        let Some(id) = self.audio.stream else {
            return;
        };
        self.gst
            .play_file(id, &file.to_string_lossy(), f64::from(self.pos_ms) / 1000.0);
        self.started();
    }

    /// Plays a Jellyfin video through the video plane, like a video file.
    async fn stream(&mut self, v: &Video, s: &State) {
        self.audio.close(&self.gst);
        if self.duration_ms == 0 {
            self.duration_ms = v.duration_ms;
        }
        if self.heard.title.is_none() {
            self.heard.title = Some(v.name.clone());
            self.heard.artist.clone_from(&v.series);
        }
        self.jelly.stopped(self.pos_ms);
        self.jelly.busy();
        self.show();
        let url = self.jelly.stream(v).await;
        self.jelly.view.busy = false;
        match url {
            Ok(url) => {
                self.jellyfin_fine();
                self.watch(&url, s);
                if self.video.is_some() {
                    self.jelly.started(self.pos_ms);
                }
            }
            Err(e) => {
                eprintln!("[files] jellyfin: cannot play {}: {e}", v.path);
                self.jellyfin_failed(e);
                self.stop();
            }
        }
    }

    /// `url` may hold a token: it goes to the plane and nowhere else.
    fn watch(&mut self, url: &str, s: &State) {
        self.audio.close(&self.gst);
        let device = s.config.audio_output_device.clone().unwrap_or_default();
        let from = self.pos_ms;
        self.video = self.plane.play(self.plane.turn(), url, &device);
        if self.video.is_none() {
            return;
        }
        self.gain = None;
        self.follow_gain(s);
        if from > 0 {
            self.plane.seek(f64::from(from) / 1000.0);
        }
        self.started();
    }

    /// Sends the video gain when a video of ours plays and it changed.
    fn follow_gain(&mut self, s: &State) {
        if !self.owns_plane() {
            return;
        }
        let gain = video_gain(s, self.audio.ducked());
        if self.gain.is_none_or(|g| (g - gain).abs() > 1e-3) {
            self.gain = Some(gain);
            self.plane.set_volume(gain);
        }
    }

    fn started(&mut self) {
        self.opened = true;
        self.playing = true;
        self.active = true;
        self.show();
    }

    fn owns_plane(&self) -> bool {
        self.video == Some(self.plane.turn())
    }

    fn leave_plane(&mut self) {
        self.closing = None;
        if self.owns_plane() {
            self.plane.stop();
        }
        self.video = None;
    }

    fn pause(&mut self) {
        self.wants = false;
        if self.owns_plane() {
            self.plane.set_rate(0.0);
        } else {
            self.audio.close(&self.gst);
        }
        self.playing = false;
        self.jelly.progress(self.pos_ms, true);
        self.show();
    }

    fn close(&mut self) {
        self.jelly.progress(self.pos_ms, true);
        if self.owns_plane() {
            self.plane.set_rate(0.0);
            self.closing = Some(0);
        }
        self.playing = false;
        self.show();
    }

    fn closed(&mut self, st: &UrlStatus) {
        let Some(waited) = self.closing else { return };
        if st.playing {
            return;
        }
        if waited < STILL_WAITS {
            self.closing = Some(waited + 1);
            return;
        }
        self.leave_plane();
        self.show();
    }

    fn stop(&mut self) {
        self.wants = false;
        self.jelly.stopped(self.pos_ms);
        self.leave_plane();
        self.audio.close(&self.gst);
        self.playing = false;
        self.active = false;
        self.show();
    }

    async fn resume(&mut self, s: &State) {
        if self.playing {
            return;
        }
        if self.owns_plane() {
            self.router.started(Kind::Files);
            self.plane.set_rate(1.0);
            self.playing = true;
            return self.show();
        }
        self.start(s).await;
    }

    async fn step(&mut self, by: isize, s: &State) {
        if self.files.is_empty() {
            return;
        }
        if by > 0 || self.pos_ms <= RESTART_MS {
            self.queue.step(by);
        }
        self.go(s).await;
    }

    async fn seek(&mut self, ms: u32, s: &State) {
        if self.file().is_none() {
            return;
        }
        self.pos_ms = ms;
        if self.owns_plane() {
            self.plane.seek(f64::from(ms) / 1000.0);
            self.show();
        } else if self.playing {
            self.start(s).await;
        } else {
            self.show();
        }
    }

    async fn ended(&mut self, s: &State) {
        self.jelly.stopped(self.duration_ms.max(self.pos_ms));
        if self.queue.ended() {
            return self.go(s).await;
        }
        self.pos_ms = 0;
        self.leave_plane();
        self.pause();
    }

    fn lost_plane(&mut self) {
        self.jelly.stopped(self.pos_ms);
        self.video = None;
        self.playing = false;
        self.active = false;
        self.show();
    }

    async fn status(&mut self, st: UrlStatus, s: &State) {
        if self.opened && st.ready && st.ended {
            return;
        }
        self.opened = false;
        if st.failed {
            eprintln!("[files] cannot play {:?}", self.file().map(Track::key));
            self.failed += 1;
            if self.failed >= self.files.len() {
                return self.stop();
            }
            self.queue.step(1);
            return self.go(s).await;
        }
        if st.ended {
            return self.ended(s).await;
        }
        if !st.ready {
            return;
        }
        self.failed = 0;
        let pos = st.position.map_or(self.pos_ms, |p| (p * 1000.0) as u32);
        let duration = st
            .duration
            .map_or(self.duration_ms, |d| (d * 1000.0) as u32);
        let tick = pos / 1000 != self.pos_ms / 1000 || duration != self.duration_ms;
        self.pos_ms = pos;
        self.duration_ms = duration;
        if self.on_jellyfin() && self.playing {
            self.jelly.progress(pos, false);
        }
        if tick {
            self.show();
        }
    }

    fn follow_volumes(&mut self, s: &State) {
        let roots = roots(s);
        if let Some(file) = self.file().and_then(Track::disk)
            && root_of(file, &roots).is_none()
        {
            self.stop();
            self.files.clear();
            self.queue.clear();
            self.heard = Heard::default();
            self.show();
        }
        let gone = self.folder.as_ref().is_some_and(|f| {
            !f.path.is_empty()
                && !is_jellyfin(&f.path)
                && root_of(Path::new(&f.path), &roots).is_none()
        });
        if gone {
            self.folder = None;
            self.show();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    hub: Arc<Hub>,
    gst: Output,
    plane: Arc<VideoPlane>,
    mut asks: FilesAsks,
    mut cmds: Commands,
    router: Arc<Router>,
    resume: Option<NowPlaying>,
    jelly: Jelly,
) {
    let mut state = hub.watch();
    let mut events = gst.subscribe();
    let (art_to, mut art_in) = mpsc::unbounded_channel();
    let mut p = Player {
        hub,
        router,
        gst,
        audio: Audio::default(),
        plane,
        video: None,
        closing: None,
        files: Vec::new(),
        jelly,
        queue: Queue::default(),
        removable: false,
        pos_ms: 0,
        duration_ms: 0,
        playing: false,
        active: false,
        opened: false,
        failed: 0,
        heard: Heard::default(),
        folder: None,
        resume: resume.filter(|r| r.player == Some(state::Player::Files)),
        wants: false,
        gain: None,
        art: None,
        art_to,
    };
    let mut volumes = Vec::new();
    {
        let first = state.borrow().clone();
        p.jelly.named(&first.config.car_name);
        let view = p.jelly.view.clone();
        p.hub.update(|s| s.jellyfin = view);
    }
    if p.resume.is_some() {
        let first = state.borrow_and_update().clone();
        volumes.clone_from(&first.library.volumes);
        p.pick_up(&first).await;
    }
    loop {
        let playing = p.playing;
        tokio::select! {
            Some(batch) = art_in.recv() => p.art_arrived(batch),
            ask = media::next(&mut asks, &mut cmds, |c| Some(from_command(c, playing))) => {
                let Some(ask) = ask else { return };
                let s = state.borrow().clone();
                match ask {
                    FilesAsk::Open(path) => p.open(&path, &s).await,
                    FilesAsk::Play(path) => p.play(&path, &s).await,
                    FilesAsk::Resume if p.files.is_empty() && p.resume.is_some() => p.wants = true,
                    FilesAsk::Resume => p.resume(&s).await,
                    FilesAsk::Pause => p.pause(),
                    FilesAsk::Stop => p.stop(),
                    FilesAsk::Close => p.close(),
                    FilesAsk::Next => p.step(1, &s).await,
                    FilesAsk::Prev => p.step(-1, &s).await,
                    FilesAsk::Seek(ms) => p.seek(ms, &s).await,
                    FilesAsk::Shuffle => {
                        p.queue.toggle_shuffle();
                        p.show();
                    }
                    FilesAsk::Repeat => {
                        p.queue.cycle_repeat();
                        p.show();
                    }
                    FilesAsk::Duck { level, ramp_ms } => {
                        p.audio.duck(&p.gst, level, ramp_ms);
                        p.follow_gain(&s);
                    }
                    FilesAsk::JellyfinSignIn(password) => p.sign_in(password, &s).await,
                    FilesAsk::JellyfinSignOut => p.sign_out().await,
                    FilesAsk::JellyfinTracks { audio, subtitle } => {
                        p.tracks(audio, subtitle, &s).await;
                    }
                }
            }
            event = events.recv() => match event {
                Ok(OutputEvent::UrlStatus { plane, status }) if Some(plane) == p.audio.stream => {
                    let s = state.borrow().clone();
                    p.status(status, &s).await;
                }
                Ok(OutputEvent::UrlStatus { plane: PLANE_VIDEO, status }) if p.video.is_some() => {
                    if p.owns_plane() && p.closing.is_some() {
                        p.closed(&status);
                    } else if p.owns_plane() {
                        let s = state.borrow().clone();
                        p.status(status, &s).await;
                    } else {
                        p.lost_plane();
                    }
                }
                Ok(OutputEvent::FileTags { stream: PLANE_VIDEO, tags }) if p.owns_plane() => {
                    let still = tags.image.is_some();
                    p.heard.take(tags);
                    if still && p.closing.is_some() {
                        p.leave_plane();
                    }
                    p.show();
                }
                Ok(OutputEvent::FileTags { stream, tags }) if Some(stream) == p.audio.stream => {
                    p.heard.take(tags);
                    p.show();
                }
                Err(broadcast::error::RecvError::Closed) => return,
                _ => {}
            },
            changed = state.changed() => {
                if changed.is_err() {
                    return;
                }
                let s = state.borrow_and_update().clone();
                if p.resume.is_some() && s.library.volumes != volumes {
                    volumes.clone_from(&s.library.volumes);
                    p.pick_up(&s).await;
                }
                p.follow_volumes(&s);
                p.jelly.named(&s.config.car_name);
                p.audio.follow(&p.gst, &s);
                p.follow_gain(&s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_video_gain_is_the_setting_ducked_and_kept_in_range() {
        let mut s = State::default();
        s.config.video_volume = 2.0;
        assert!((video_gain(&s, 1.0) - 2.0).abs() < 1e-9);
        assert!(
            (video_gain(&s, 0.25) - 0.5).abs() < 1e-9,
            "a prompt ducks the video"
        );
        s.config.video_volume = 9.0;
        assert!((video_gain(&s, 1.0) - 3.0).abs() < 1e-9);
        s.config.video_volume = f64::NAN;
        assert!((video_gain(&s, 1.0) - 1.0).abs() < 1e-9);
    }

    fn tree(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("livi-local-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        for f in ["b.flac", "A.mp3", "._A.mp3", "cover.jpg", ".hidden.flac"] {
            std::fs::write(dir.join("Artist/Album").join(f), b"").unwrap();
        }
        std::fs::create_dir_all(dir.join("Artist/.Trashes")).unwrap();
        dir
    }

    #[test]
    fn a_file_url_escapes_what_a_uri_cannot_hold() {
        assert_eq!(
            file_url(Path::new("/Musik/Ärzte & Co/a b#1.mp4")),
            "file:///Musik/%C3%84rzte%20%26%20Co/a%20b%231.mp4"
        );
    }

    #[cfg(feature = "video-files")]
    #[test]
    fn a_folder_marks_its_videos() {
        let dir = tree("video");
        std::fs::write(dir.join("Artist/Album/clip.mp4"), b"").unwrap();
        let seen: Vec<_> = list(&dir.join("Artist/Album"))
            .into_iter()
            .map(|e| (e.name, e.video))
            .collect();
        assert_eq!(
            seen,
            [
                ("A.mp3".to_string(), false),
                ("b.flac".to_string(), false),
                ("clip.mp4".to_string(), true)
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_lists_folders_first_then_its_audio() {
        let dir = tree("list");
        let names = |d: &Path| list(d).into_iter().map(|e| e.name).collect::<Vec<_>>();
        assert_eq!(names(&dir.join("Artist")), ["Album"]);
        assert_eq!(names(&dir.join("Artist/Album")), ["A.mp3", "b.flac"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_paths_inside_a_volume_open() {
        let dir = tree("open");
        let mut s = State::default();
        s.library.volumes.push(livi_core_proto::state::Volume {
            kind: VolumeKind::Removable,
            name: "MUSIC".into(),
            path: dir.to_string_lossy().into_owned(),
            tracks: 0,
            waking: false,
        });
        let album = folder(&dir.join("Artist/Album").to_string_lossy(), &s).unwrap();
        assert_eq!(album.name, "Album");
        assert_eq!(album.entries.len(), 2);
        let root = folder(&dir.to_string_lossy(), &s).unwrap();
        assert_eq!(root.parent, None, "the volume is the top");
        assert!(folder(&dir.join("Artist/..").join("..").to_string_lossy(), &s).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_router_commands_become_files_asks() {
        let key = |c| Command::Media(c);
        assert_eq!(
            from_command(key(MediaControl::PlayPause), true),
            FilesAsk::Pause
        );
        assert_eq!(
            from_command(key(MediaControl::PlayPause), false),
            FilesAsk::Resume
        );
        assert_eq!(from_command(Command::Stop, true), FilesAsk::Stop);
    }
}
