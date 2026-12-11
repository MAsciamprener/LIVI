// SPDX-FileCopyrightText: 2026 MAsciamprener
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

//! A small Jellyfin client: the server address, the `Authorization` header,
//! the endpoint URLs LIVI needs, and the response types.
//!
//! Everything in this file is pure and tested; the network calls live in
//! [`client`] behind the `net` feature.

use std::collections::HashMap;
use std::fmt;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use url::Url;

#[cfg(feature = "net")]
pub mod client;

/// Jellyfin counts time in ticks of 100 ns.
pub const TICKS_PER_MS: u64 = 10_000;

pub fn ticks_to_ms(ticks: u64) -> u64 {
    ticks / TICKS_PER_MS
}

pub fn ms_to_ticks(ms: u64) -> u64 {
    ms.saturating_mul(TICKS_PER_MS)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The server address is not a usable http(s) URL.
    BadServer(String),
    /// Wrong user name or password, or the token was revoked.
    Unauthorized,
    /// The server answered with another non-success status.
    Status(u16),
    /// The request never got an answer (DNS, TLS, timeout, no network).
    Network(String),
    /// The answer was not the JSON we expected.
    Parse(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadServer(why) => write!(f, "bad server address: {why}"),
            Error::Unauthorized => f.write_str("not signed in, or wrong user name or password"),
            Error::Status(code) => write!(f, "server answered HTTP {code}"),
            Error::Network(why) => write!(f, "network error: {why}"),
            Error::Parse(why) => write!(f, "unexpected answer: {why}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// A network failure with its causes, since the outer error alone
    /// ("error sending request") does not say whether DNS, the connection
    /// or the certificate failed. Pass errors without their URL: a URL can
    /// carry a token.
    pub fn network(e: &(dyn std::error::Error + 'static)) -> Self {
        let mut why = e.to_string();
        let mut next = e.source();
        while let Some(cause) = next {
            let text = cause.to_string();
            if !why.contains(&text) {
                why.push_str(": ");
                why.push_str(&text);
            }
            next = cause.source();
        }
        Error::Network(why)
    }
}

/// The server's base address. A reverse-proxy sub-path such as
/// `https://example.com/jellyfin` is kept, so endpoints join below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server(Url);

impl Server {
    pub fn parse(address: &str) -> Result<Self, Error> {
        let address = address.trim();
        let mut url = Url::parse(address).map_err(|e| Error::BadServer(e.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::BadServer(format!(
                "scheme must be http or https, not {}",
                url.scheme()
            )));
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err(Error::BadServer("no host".into()));
        }
        url.set_query(None);
        url.set_fragment(None);
        if !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        Ok(Self(url))
    }

    pub fn url(&self) -> &Url {
        &self.0
    }

    /// `path` is relative to the base and must not start with `/`.
    fn endpoint(&self, path: &str, query: &[(&str, &str)]) -> Url {
        let mut url = self
            .0
            .join(path)
            .expect("endpoint paths are fixed relative paths");
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        url
    }

    pub fn public_info(&self) -> Url {
        self.endpoint("System/Info/Public", &[])
    }

    pub fn sign_in(&self) -> Url {
        self.endpoint("Users/AuthenticateByName", &[])
    }

    /// The user's libraries (Movies, Shows, ...). Jellyfin 10.9 or newer.
    pub fn views(&self, user_id: &str) -> Url {
        self.endpoint("UserViews", &[("userId", user_id)])
    }

    /// The children of a library, series, season or folder, in play order.
    pub fn children(&self, user_id: &str, parent_id: &str, start: u32, limit: u32) -> Url {
        let (start, limit) = (start.to_string(), limit.to_string());
        self.endpoint(
            "Items",
            &[
                ("userId", user_id),
                ("parentId", parent_id),
                ("sortBy", "ParentIndexNumber,IndexNumber,SortName"),
                ("sortOrder", "Ascending"),
                ("fields", "PrimaryImageAspectRatio"),
                ("enableImageTypes", "Primary"),
                ("imageTypeLimit", "1"),
                ("startIndex", &start),
                ("limit", &limit),
            ],
        )
    }

    /// One item, for the name of a folder opened by id.
    pub fn item(&self, item_id: &str, user_id: &str) -> Url {
        self.endpoint(&format!("Items/{}", seg(item_id)), &[("userId", user_id)])
    }

    /// Ends the session and makes the server forget its token.
    pub fn logout(&self) -> Url {
        self.endpoint("Sessions/Logout", &[])
    }

    /// Videos started but not finished ("Continue Watching").
    pub fn resume(&self, user_id: &str, limit: u32) -> Url {
        let limit = limit.to_string();
        self.endpoint(
            "UserItems/Resume",
            &[
                ("userId", user_id),
                ("mediaTypes", "Video"),
                ("enableImageTypes", "Primary"),
                ("imageTypeLimit", "1"),
                ("limit", &limit),
            ],
        )
    }

    /// Cover art, scaled by the server and always as JPEG, which LIVI
    /// decodes everywhere (a server may otherwise answer with WebP). Public
    /// on a stock server, so no token goes in the URL.
    pub fn image(&self, item_id: &str, tag: &str, max_height: u32) -> Url {
        let max_height = max_height.to_string();
        self.endpoint(
            &format!("Items/{}/Images/Primary", seg(item_id)),
            &[
                ("maxHeight", &max_height),
                ("quality", "80"),
                ("format", "Jpg"),
                ("tag", tag),
            ],
        )
    }

    /// Where LIVI asks the server how to play an item. The server answers
    /// with its own stream URL, so the stream path and the name of the token
    /// parameter follow whatever that server version accepts (Jellyfin 12
    /// refuses the old `api_key` parameter on a hand-built URL).
    pub fn playback_info(&self, item_id: &str, user_id: &str) -> Url {
        self.endpoint(
            &format!("Items/{}/PlaybackInfo", seg(item_id)),
            &[("userId", user_id)],
        )
    }

    /// Turns a server-relative URL such as a `TranscodingUrl` into a full
    /// one on this server, without doubling a reverse-proxy sub-path the
    /// server may already have put in front.
    pub fn resolve(&self, relative: &str) -> Result<Url, Error> {
        if relative.starts_with("http://") || relative.starts_with("https://") {
            let url = Url::parse(relative).map_err(|e| Error::Parse(e.to_string()))?;
            if url.origin() != self.0.origin() {
                return Err(Error::Parse("stream URL points at another host".into()));
            }
            return Ok(url);
        }
        let rel = relative
            .strip_prefix(self.0.path())
            .unwrap_or_else(|| relative.trim_start_matches('/'));
        self.0.join(rel).map_err(|e| Error::Parse(e.to_string()))
    }

    pub fn playing(&self) -> Url {
        self.endpoint("Sessions/Playing", &[])
    }

    pub fn progress(&self) -> Url {
        self.endpoint("Sessions/Playing/Progress", &[])
    }

    pub fn stopped(&self) -> Url {
        self.endpoint("Sessions/Playing/Stopped", &[])
    }
}

/// One path segment, so an id can never climb out of its endpoint.
fn seg(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

/// encodeURIComponent's set, which Jellyfin's own clients use for header values.
const HEADER_VALUE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// How LIVI names itself to the server. `id` must stay the same across
/// restarts, or every start shows up as a new device in Jellyfin's dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub client: String,
    pub name: String,
    pub id: String,
    pub version: String,
}

impl Device {
    /// The `Authorization` header value, with the token once signed in.
    pub fn header(&self, token: Option<&str>) -> String {
        let v = |s: &str| utf8_percent_encode(s, HEADER_VALUE).to_string();
        let mut h = format!(
            "MediaBrowser Client=\"{}\", Device=\"{}\", DeviceId=\"{}\", Version=\"{}\"",
            v(&self.client),
            v(&self.name),
            v(&self.id),
            v(&self.version)
        );
        if let Some(token) = token {
            h.push_str(&format!(", Token=\"{}\"", v(token)));
        }
        h
    }
}

/// A signed-in user. Store this (never the password) to stay signed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Auth {
    pub device: Device,
    pub user_id: String,
    pub user_name: String,
    pub token: String,
}

/// What the Pi asks the server for. The defaults suit a Raspberry Pi 3B:
/// its hardware decoder takes H.264 up to 1080p, but 720p at 4 Mb/s keeps
/// a phone hotspot and the server's transcoder comfortable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    pub max_width: u32,
    pub max_height: u32,
    pub max_video_bitrate: u32,
    pub audio_bitrate: u32,
    pub audio_channels: u8,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            max_width: 1280,
            max_height: 720,
            max_video_bitrate: 4_000_000,
            audio_bitrate: 192_000,
            audio_channels: 2,
        }
    }
}

/// Which audio and subtitle tracks to play, by the server's stream index
/// (`MediaTrack::index`). No audio choice means the server's default track;
/// no subtitle choice means subtitles off. A chosen subtitle is burned into
/// the picture by the server, so the Pi needs no subtitle renderer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tracks {
    pub audio: Option<u32>,
    pub subtitle: Option<u32>,
}

impl Profile {
    /// The `PlaybackInfo` request body. No direct-play profiles: the Pi
    /// always gets HLS with H.264 and AAC, which the server makes by copying
    /// streams that already fit the limits below and transcoding the rest.
    ///
    /// `media_source_id` must be named: the server applies the chosen
    /// audio and subtitle tracks only to the media source the request names
    /// (`MediaInfoHelper.SetDeviceSpecificData`), and without one it burns in
    /// the file's default subtitle. For a plain item it equals the item id.
    pub fn playback_request(
        &self,
        user_id: &str,
        media_source_id: &str,
        start_ms: u64,
        tracks: Tracks,
    ) -> serde_json::Value {
        let channels = self.audio_channels.to_string();
        let le = |property: &str, value: String| {
            serde_json::json!({
                "Condition": "LessThanEqual",
                "Property": property,
                "Value": value,
                "IsRequired": false,
            })
        };
        serde_json::json!({
            "UserId": user_id,
            "MediaSourceId": media_source_id,
            "StartTimeTicks": ms_to_ticks(start_ms),
            "MaxStreamingBitrate": self.max_video_bitrate + self.audio_bitrate,
            "MaxAudioChannels": self.audio_channels,
            "AudioStreamIndex": tracks.audio,
            "SubtitleStreamIndex": tracks.subtitle.map_or(-1, i64::from),
            "EnableDirectPlay": false,
            "EnableDirectStream": false,
            "EnableTranscoding": true,
            "AllowVideoStreamCopy": true,
            "AllowAudioStreamCopy": true,
            "AutoOpenLiveStream": true,
            "DeviceProfile": {
                "Name": "LIVI",
                "MaxStreamingBitrate": self.max_video_bitrate + self.audio_bitrate,
                "DirectPlayProfiles": [],
                "TranscodingProfiles": [{
                    "Type": "Video",
                    "Container": "ts",
                    "VideoCodec": "h264",
                    "AudioCodec": "aac",
                    "Protocol": "hls",
                    "Context": "Streaming",
                    "MaxAudioChannels": channels,
                    "MinSegments": 1,
                    "BreakOnNonKeyFrames": true,
                }],
                "CodecProfiles": [{
                    "Type": "Video",
                    "Codec": "h264",
                    "Conditions": [
                        le("Width", self.max_width.to_string()),
                        le("Height", self.max_height.to_string()),
                        le("VideoBitrate", self.max_video_bitrate.to_string()),
                        le("VideoBitDepth", "8".into()),
                    ],
                }],
                "ContainerProfiles": [],
                "SubtitleProfiles": [],
            },
        })
    }
}

/// The server's answer to `PlaybackInfo`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct PlaybackInfo {
    pub media_sources: Vec<MediaSource>,
    pub play_session_id: Option<String>,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct MediaSource {
    pub id: String,
    pub transcoding_url: Option<String>,
    pub transcoding_sub_protocol: Option<String>,
    pub run_time_ticks: Option<u64>,
    pub media_streams: Vec<MediaTrack>,
}

/// One stream inside a file: a video, audio or subtitle track.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct MediaTrack {
    pub index: u32,
    #[serde(rename = "Type")]
    pub kind: String,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub display_title: Option<String>,
    pub channels: Option<u32>,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_external: bool,
}

impl MediaTrack {
    pub fn is_audio(&self) -> bool {
        self.kind == "Audio"
    }

    pub fn is_subtitle(&self) -> bool {
        self.kind == "Subtitle"
    }

    /// The server's own name for the track ("English - Dolby Digital - 5.1 -
    /// Default"), or the language and codec when it gives none.
    pub fn label(&self) -> String {
        if let Some(t) = self.display_title.as_deref().filter(|t| !t.is_empty()) {
            return t.to_owned();
        }
        let parts: Vec<&str> = [
            self.language.as_deref(),
            self.title.as_deref(),
            self.codec.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect();
        if parts.is_empty() {
            format!("Track {}", self.index)
        } else {
            parts.join(" - ")
        }
    }
}

/// What GStreamer is handed. When `token_in_url` is false the server left
/// the token out and the player must send the `Authorization` header itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    pub url: Url,
    pub media_source_id: String,
    pub play_session_id: String,
    pub token_in_url: bool,
    /// Every audio and subtitle track the file has, for a track picker.
    pub tracks: Vec<MediaTrack>,
    /// What the server actually put in the stream.
    pub chosen: Tracks,
}

impl Stream {
    pub fn audio_tracks(&self) -> impl Iterator<Item = &MediaTrack> {
        self.tracks.iter().filter(|t| t.is_audio())
    }

    pub fn subtitle_tracks(&self) -> impl Iterator<Item = &MediaTrack> {
        self.tracks.iter().filter(|t| t.is_subtitle())
    }
}

/// A stream index from the URL; Jellyfin uses -1 for "none".
fn index_in(url: &Url, key: &str) -> Option<u32> {
    url.query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| v.parse::<i64>().ok())
        .and_then(|i| u32::try_from(i).ok())
}

impl PlaybackInfo {
    pub fn into_stream(self, server: &Server, token: &str) -> Result<Stream, Error> {
        if let Some(code) = self.error_code {
            return Err(Error::Parse(format!("server cannot play this: {code}")));
        }
        let source = self
            .media_sources
            .into_iter()
            .find(|s| s.transcoding_url.is_some())
            .ok_or_else(|| Error::Parse("no stream offered".into()))?;
        let url = server.resolve(source.transcoding_url.as_deref().unwrap_or_default())?;
        let token_in_url = url.query_pairs().any(|(_, v)| v == token);
        let play_session_id = self
            .play_session_id
            .or_else(|| {
                url.query_pairs()
                    .find(|(k, _)| k.eq_ignore_ascii_case("PlaySessionId"))
                    .map(|(_, v)| v.into_owned())
            })
            .unwrap_or_default();
        let chosen = Tracks {
            audio: index_in(&url, "AudioStreamIndex"),
            subtitle: index_in(&url, "SubtitleStreamIndex"),
        };
        let tracks = source
            .media_streams
            .into_iter()
            .filter(|t| t.is_audio() || t.is_subtitle())
            .collect();
        Ok(Stream {
            url,
            media_source_id: source.id,
            play_session_id,
            token_in_url,
            tracks,
            chosen,
        })
    }
}

/// A URL or log line with the token replaced, safe to print or paste.
pub fn mask(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_owned();
    }
    text.replace(token, "***")
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct PublicInfo {
    pub server_name: Option<String>,
    pub version: Option<String>,
    pub id: Option<String>,
}

#[cfg_attr(not(feature = "net"), allow(dead_code))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct SignedIn {
    pub user: SignedInUser,
    pub access_token: String,
}

#[cfg_attr(not(feature = "net"), allow(dead_code))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct SignedInUser {
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct Items {
    pub items: Vec<Item>,
    pub total_record_count: u32,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct Item {
    pub id: String,
    pub name: String,
    #[serde(rename = "Type")]
    pub kind: String,
    pub is_folder: bool,
    pub media_type: Option<String>,
    pub collection_type: Option<String>,
    pub run_time_ticks: Option<u64>,
    pub production_year: Option<u32>,
    pub index_number: Option<u32>,
    pub parent_index_number: Option<u32>,
    pub series_name: Option<String>,
    pub series_id: Option<String>,
    pub series_primary_image_tag: Option<String>,
    pub image_tags: HashMap<String, String>,
    pub user_data: Option<UserData>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct UserData {
    pub playback_position_ticks: u64,
    pub played: bool,
}

impl Item {
    pub fn playable(&self) -> bool {
        !self.is_folder && self.media_type.as_deref() == Some("Video")
    }

    pub fn duration_ms(&self) -> Option<u64> {
        self.run_time_ticks.map(ticks_to_ms)
    }

    pub fn resume_ms(&self) -> u64 {
        self.user_data
            .as_ref()
            .map_or(0, |u| ticks_to_ms(u.playback_position_ticks))
    }

    pub fn image_tag(&self) -> Option<&str> {
        self.image_tags.get("Primary").map(String::as_str)
    }

    /// The item and tag to fetch a picture of this item from: its own, or
    /// for an episode without one, its series' poster.
    pub fn picture(&self) -> Option<(&str, &str)> {
        if let Some(tag) = self.image_tag() {
            return Some((self.id.as_str(), tag));
        }
        Some((
            self.series_id.as_deref()?,
            self.series_primary_image_tag.as_deref()?,
        ))
    }

    /// A line for a list: "S1E3 · Name" for episodes, "Name (2009)" for films.
    pub fn label(&self) -> String {
        match (
            self.kind.as_str(),
            self.parent_index_number,
            self.index_number,
        ) {
            ("Episode", Some(s), Some(e)) => format!("S{s}E{e} · {}", self.name),
            ("Episode", None, Some(e)) => format!("E{e} · {}", self.name),
            (_, _, _) => match self.production_year {
                Some(y) if self.kind == "Movie" => format!("{} ({y})", self.name),
                _ => self.name.clone(),
            },
        }
    }
}

#[cfg_attr(not(feature = "net"), allow(dead_code))]
pub(crate) fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(body).map_err(|e| Error::Parse(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> Device {
        Device {
            client: "LIVI".into(),
            name: "Agila Pi".into(),
            id: "dev-1".into(),
            version: "10.8.0".into(),
        }
    }

    fn query(url: &Url) -> HashMap<String, String> {
        url.query_pairs().into_owned().collect()
    }

    #[test]
    fn an_item_and_the_logout_have_their_own_routes() {
        let s = Server::parse("https://jf.example.com/jf").unwrap();
        let item = s.item("a/b", "u1");
        assert_eq!(item.path(), "/jf/Items/a%2Fb");
        assert_eq!(query(&item)["userId"], "u1");
        assert_eq!(
            s.logout().as_str(),
            "https://jf.example.com/jf/Sessions/Logout"
        );
    }

    #[test]
    fn a_server_keeps_its_sub_path_and_drops_query_and_fragment() {
        let s = Server::parse(" https://media.example.com/jellyfin?x=1#top ").unwrap();
        assert_eq!(s.url().as_str(), "https://media.example.com/jellyfin/");
        assert_eq!(
            s.public_info().as_str(),
            "https://media.example.com/jellyfin/System/Info/Public"
        );
        let root = Server::parse("https://jf.example.com").unwrap();
        assert_eq!(
            root.sign_in().as_str(),
            "https://jf.example.com/Users/AuthenticateByName"
        );
    }

    #[test]
    fn only_http_and_https_servers_are_taken() {
        assert!(matches!(
            Server::parse("ftp://jf.example.com"),
            Err(Error::BadServer(_))
        ));
        assert!(matches!(
            Server::parse("jf.example.com"),
            Err(Error::BadServer(_))
        ));
        assert!(Server::parse("http://192.168.1.20:8096").is_ok());
    }

    #[test]
    fn the_header_names_the_device_and_adds_the_token_once_signed_in() {
        let d = device();
        assert_eq!(
            d.header(None),
            "MediaBrowser Client=\"LIVI\", Device=\"Agila%20Pi\", DeviceId=\"dev-1\", Version=\"10.8.0\""
        );
        assert!(d.header(Some("abc")).ends_with(", Token=\"abc\""));
    }

    #[test]
    fn a_quote_or_comma_cannot_break_the_header() {
        let mut d = device();
        d.name = "a\",b".into();
        assert!(d.header(None).contains("Device=\"a%22%2Cb\""));
    }

    #[test]
    fn listing_asks_for_one_page_in_play_order() {
        let s = Server::parse("https://jf.example.com").unwrap();
        let url = s.children("u1", "lib9", 50, 25);
        assert_eq!(url.path(), "/Items");
        let q = query(&url);
        assert_eq!(q["userId"], "u1");
        assert_eq!(q["parentId"], "lib9");
        assert_eq!(q["startIndex"], "50");
        assert_eq!(q["limit"], "25");
        assert_eq!(q["sortBy"], "ParentIndexNumber,IndexNumber,SortName");
    }

    #[test]
    fn the_playback_request_asks_for_h264_and_aac_over_hls_within_the_profile() {
        let b = Profile::default().playback_request("u1", "m1", 90_000, Tracks::default());
        assert_eq!(b["UserId"], "u1");
        assert_eq!(
            b["MediaSourceId"], "m1",
            "or the server ignores the track choice"
        );
        assert_eq!(b["SubtitleStreamIndex"], -1);
        assert!(b["AudioStreamIndex"].is_null());
        assert_eq!(b["StartTimeTicks"], 900_000_000u64);
        assert_eq!(b["EnableDirectPlay"], false);
        assert_eq!(b["EnableTranscoding"], true);
        let t = &b["DeviceProfile"]["TranscodingProfiles"][0];
        assert_eq!(t["VideoCodec"], "h264");
        assert_eq!(t["AudioCodec"], "aac");
        assert_eq!(t["Protocol"], "hls");
        assert_eq!(t["Container"], "ts");
        let c = &b["DeviceProfile"]["CodecProfiles"][0]["Conditions"];
        assert_eq!(c[0]["Property"], "Width");
        assert_eq!(c[0]["Value"], "1280");
        assert_eq!(c[1]["Value"], "720");
    }

    #[test]
    fn a_transcoding_url_resolves_on_the_server_without_doubling_its_sub_path() {
        let s = Server::parse("https://media.example.com/jf").unwrap();
        let bare = s.resolve("/videos/abc/master.m3u8?x=1").unwrap();
        assert_eq!(
            bare.as_str(),
            "https://media.example.com/jf/videos/abc/master.m3u8?x=1"
        );
        let prefixed = s.resolve("/jf/videos/abc/master.m3u8").unwrap();
        assert_eq!(
            prefixed.as_str(),
            "https://media.example.com/jf/videos/abc/master.m3u8"
        );
        assert!(s.resolve("https://evil.example.net/x.m3u8").is_err());
        assert!(s.resolve("https://media.example.com/jf/x.m3u8").is_ok());
    }

    #[test]
    fn a_playback_answer_becomes_a_stream_and_notices_the_token() {
        let s = Server::parse("https://jf.example.com").unwrap();
        let body = br#"{
            "MediaSources": [{"Id": "src1", "SupportsTranscoding": true,
              "TranscodingUrl": "/videos/abc/master.m3u8?MediaSourceId=src1&PlaySessionId=ps9&ApiKey=tok",
              "TranscodingSubProtocol": "hls"}],
            "PlaySessionId": "ps9"
        }"#;
        let info: PlaybackInfo = parse(body).unwrap();
        let st = info.into_stream(&s, "tok").unwrap();
        assert_eq!(st.media_source_id, "src1");
        assert_eq!(st.play_session_id, "ps9");
        assert!(st.token_in_url);
        assert_eq!(st.url.path(), "/videos/abc/master.m3u8");

        let no_token: PlaybackInfo = parse(
            br#"{"MediaSources": [{"Id": "s", "TranscodingUrl": "/v/m.m3u8?PlaySessionId=p2"}]}"#,
        )
        .unwrap();
        let st = no_token.into_stream(&s, "tok").unwrap();
        assert!(!st.token_in_url);
        assert_eq!(st.play_session_id, "p2");
    }

    #[test]
    fn chosen_tracks_go_into_the_request() {
        let tracks = Tracks {
            audio: Some(2),
            subtitle: Some(5),
        };
        let b = Profile::default().playback_request("u1", "m1", 0, tracks);
        assert_eq!(b["AudioStreamIndex"], 2);
        assert_eq!(b["SubtitleStreamIndex"], 5);
    }

    #[test]
    fn a_stream_lists_its_tracks_and_what_the_server_used() {
        let s = Server::parse("https://jf.example.com").unwrap();
        let body = br#"{
            "MediaSources": [{"Id": "src1",
              "TranscodingUrl": "/videos/abc/master.m3u8?AudioStreamIndex=2&SubtitleStreamIndex=-1&ApiKey=tok",
              "MediaStreams": [
                {"Index": 0, "Type": "Video", "Codec": "hevc"},
                {"Index": 1, "Type": "Audio", "Language": "jpn", "Codec": "flac",
                 "DisplayTitle": "Japanese - FLAC - Stereo - Default", "IsDefault": true},
                {"Index": 2, "Type": "Audio", "Language": "eng", "Codec": "ac3"},
                {"Index": 3, "Type": "Subtitle", "Language": "eng", "Codec": "subrip",
                 "IsForced": true},
                {"Index": 4, "Type": "Subtitle", "Codec": "ass", "IsExternal": true}
              ]}]
        }"#;
        let info: PlaybackInfo = parse(body).unwrap();
        let st = info.into_stream(&s, "tok").unwrap();
        assert_eq!(
            st.chosen,
            Tracks {
                audio: Some(2),
                subtitle: None
            }
        );
        let audio: Vec<String> = st.audio_tracks().map(MediaTrack::label).collect();
        assert_eq!(audio, ["Japanese - FLAC - Stereo - Default", "eng - ac3"]);
        let subs: Vec<u32> = st.subtitle_tracks().map(|t| t.index).collect();
        assert_eq!(subs, [3, 4]);
        assert!(st.subtitle_tracks().next().unwrap().is_forced);
        assert_eq!(st.subtitle_tracks().nth(1).unwrap().label(), "ass");
        assert!(!st.tracks.iter().any(|t| t.kind == "Video"));
    }

    #[test]
    fn a_track_with_no_names_is_called_by_its_index() {
        let t = MediaTrack {
            index: 7,
            kind: "Subtitle".into(),
            ..MediaTrack::default()
        };
        assert_eq!(t.label(), "Track 7");
    }

    #[test]
    fn a_refusal_or_an_empty_answer_is_an_error() {
        let s = Server::parse("https://jf.example.com").unwrap();
        let refused: PlaybackInfo =
            parse(br#"{"MediaSources": [], "ErrorCode": "NotAllowed"}"#).unwrap();
        assert!(
            matches!(refused.into_stream(&s, "t"), Err(Error::Parse(m)) if m.contains("NotAllowed"))
        );
        let empty: PlaybackInfo = parse(br#"{"MediaSources": [{"Id": "s"}]}"#).unwrap();
        assert!(empty.into_stream(&s, "t").is_err());
    }

    #[test]
    fn masking_hides_the_token_everywhere() {
        assert_eq!(mask("a?ApiKey=tok&b=tok", "tok"), "a?ApiKey=***&b=***");
        assert_eq!(mask("nothing", ""), "nothing");
    }

    #[test]
    fn an_id_cannot_leave_its_path_segment() {
        let s = Server::parse("https://jf.example.com").unwrap();
        let url = s.playback_info("../../Users", "u1");
        assert!(url.path().starts_with("/Items/"));
        assert!(url.path().ends_with("/PlaybackInfo"));
        let img = s.image("a/b", "t", 300);
        assert_eq!(img.path(), "/Items/a%2Fb/Images/Primary");
        let q: HashMap<_, _> = img.query_pairs().into_owned().collect();
        assert_eq!(q["format"], "Jpg", "JPEG, which LIVI can decode");
        assert_eq!(q["maxHeight"], "300");
        assert!(!q.contains_key("api_key") && !q.contains_key("ApiKey"));
    }

    #[test]
    fn ticks_and_milliseconds_convert_both_ways() {
        assert_eq!(ticks_to_ms(72_000_000_000), 7_200_000);
        assert_eq!(ms_to_ticks(1_500), 15_000_000);
        assert_eq!(ms_to_ticks(u64::MAX), u64::MAX);
    }

    #[test]
    fn a_page_of_items_parses_and_labels_itself() {
        let body = br#"{
            "Items": [
                {"Id": "m1", "Name": "Heat", "Type": "Movie", "IsFolder": false,
                 "MediaType": "Video", "ProductionYear": 1995, "RunTimeTicks": 102000000000,
                 "ImageTags": {"Primary": "tagA"},
                 "UserData": {"PlaybackPositionTicks": 6000000000, "Played": false}},
                {"Id": "e1", "Name": "Pilot", "Type": "Episode", "IsFolder": false,
                 "MediaType": "Video", "ParentIndexNumber": 1, "IndexNumber": 3,
                 "SeriesName": "Show", "SeriesId": "s1", "SeriesPrimaryImageTag": "tagS"},
                {"Id": "s1", "Name": "Show", "Type": "Series", "IsFolder": true,
                 "SomethingNew": [1, 2, 3]}
            ],
            "TotalRecordCount": 3,
            "StartIndex": 0
        }"#;
        let page: Items = parse(body).unwrap();
        assert_eq!(page.total_record_count, 3);
        let [movie, episode, series] = &page.items[..] else {
            panic!("three items")
        };
        assert_eq!(movie.label(), "Heat (1995)");
        assert!(movie.playable());
        assert_eq!(movie.duration_ms(), Some(10_200_000));
        assert_eq!(movie.resume_ms(), 600_000);
        assert_eq!(movie.image_tag(), Some("tagA"));
        assert_eq!(movie.picture(), Some(("m1", "tagA")));
        assert_eq!(episode.label(), "S1E3 · Pilot");
        assert_eq!(episode.picture(), Some(("s1", "tagS")), "the series poster");
        assert!(episode.playable());
        assert_eq!(episode.resume_ms(), 0);
        assert!(!series.playable());
        assert_eq!(series.label(), "Show");
        assert_eq!(series.picture(), None, "no picture at all");
    }

    #[test]
    fn a_sign_in_answer_gives_the_user_and_token() {
        let body = br#"{"User": {"Id": "u1", "Name": "car", "Policy": {}},
                        "AccessToken": "tok", "ServerId": "srv", "SessionInfo": {}}"#;
        let s: SignedIn = parse(body).unwrap();
        assert_eq!(s.user.id, "u1");
        assert_eq!(s.user.name, "car");
        assert_eq!(s.access_token, "tok");
        assert!(matches!(parse::<SignedIn>(b"{}"), Err(Error::Parse(_))));
    }

    #[test]
    fn a_network_error_names_its_cause() {
        #[derive(Debug)]
        struct Layer(&'static str, Option<Box<Layer>>);
        impl fmt::Display for Layer {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for Layer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.1.as_deref().map(|l| l as _)
            }
        }
        let e = Layer(
            "error sending request",
            Some(Box::new(Layer(
                "client error (Connect)",
                Some(Box::new(Layer("dns error", None))),
            ))),
        );
        assert_eq!(
            Error::network(&e).to_string(),
            "network error: error sending request: client error (Connect): dns error"
        );
    }
}
