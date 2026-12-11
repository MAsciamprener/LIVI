// SPDX-FileCopyrightText: 2026 MAsciamprener
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

//! The network side. The caller hands in its `reqwest::Client`, so LIVI's
//! own builder (with Android's root certificates) is used everywhere.

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Method, StatusCode};
use serde_json::json;
use url::Url;

use crate::{
    Auth, Device, Error, Item, Items, PlaybackInfo, Profile, PublicInfo, Server, SignedIn, Stream,
    Tracks, ms_to_ticks, parse,
};

pub struct Client {
    http: reqwest::Client,
    server: Server,
}

impl Client {
    pub fn new(http: reqwest::Client, server: Server) -> Self {
        Self { http, server }
    }

    pub fn server(&self) -> &Server {
        &self.server
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        header: String,
        body: Option<serde_json::Value>,
    ) -> Result<Vec<u8>, Error> {
        let mut req = self.http.request(method, url).header(AUTHORIZATION, header);
        if let Some(body) = body {
            req = req
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }
        let res = req
            .send()
            .await
            .map_err(|e| Error::network(&e.without_url()))?;
        match res.status() {
            s if s.is_success() => Ok(res
                .bytes()
                .await
                .map_err(|e| Error::network(&e.without_url()))?
                .to_vec()),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(Error::Unauthorized),
            s => Err(Error::Status(s.as_u16())),
        }
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, url: Url, auth: &Auth) -> Result<T, Error> {
        let header = auth.device.header(Some(&auth.token));
        parse(&self.send(Method::GET, url, header, None).await?)
    }

    /// Reachability check; needs no sign-in.
    pub async fn public_info(&self, device: &Device) -> Result<PublicInfo, Error> {
        let body = self
            .send(
                Method::GET,
                self.server.public_info(),
                device.header(None),
                None,
            )
            .await?;
        parse(&body)
    }

    /// Signs in once. Keep the returned [`Auth`]; the password is not needed again.
    pub async fn sign_in(&self, device: Device, user: &str, password: &str) -> Result<Auth, Error> {
        let body = json!({ "Username": user, "Pw": password });
        let answer = self
            .send(
                Method::POST,
                self.server.sign_in(),
                device.header(None),
                Some(body),
            )
            .await?;
        let s: SignedIn = parse(&answer)?;
        Ok(Auth {
            device,
            user_id: s.user.id,
            user_name: s.user.name,
            token: s.access_token,
        })
    }

    pub async fn views(&self, auth: &Auth) -> Result<Items, Error> {
        self.get(self.server.views(&auth.user_id), auth).await
    }

    pub async fn children(
        &self,
        auth: &Auth,
        parent_id: &str,
        start: u32,
        limit: u32,
    ) -> Result<Items, Error> {
        self.get(
            self.server.children(&auth.user_id, parent_id, start, limit),
            auth,
        )
        .await
    }

    pub async fn item(&self, auth: &Auth, item_id: &str) -> Result<Item, Error> {
        self.get(self.server.item(item_id, &auth.user_id), auth)
            .await
    }

    /// The JPEG bytes of a picture from [`Server::image`].
    pub async fn image(
        &self,
        auth: &Auth,
        item_id: &str,
        tag: &str,
        max_height: u32,
    ) -> Result<Vec<u8>, Error> {
        let header = auth.device.header(Some(&auth.token));
        self.send(
            Method::GET,
            self.server.image(item_id, tag, max_height),
            header,
            None,
        )
        .await
    }

    /// Revokes the token on the server. Call before forgetting it.
    pub async fn sign_out(&self, auth: &Auth) -> Result<(), Error> {
        let header = auth.device.header(Some(&auth.token));
        self.send(Method::POST, self.server.logout(), header, None)
            .await
            .map(drop)
    }

    pub async fn resume(&self, auth: &Auth, limit: u32) -> Result<Items, Error> {
        self.get(self.server.resume(&auth.user_id, limit), auth)
            .await
    }

    /// Asks the server how to play `item_id` on the Pi and returns the
    /// stream it offers, starting at `start_ms` with the chosen `tracks`.
    /// To switch track while playing, call this again with the current
    /// position: a transcoded stream is rebuilt by the server.
    pub async fn playback(
        &self,
        auth: &Auth,
        item_id: &str,
        profile: &Profile,
        start_ms: u64,
        tracks: Tracks,
    ) -> Result<Stream, Error> {
        let header = auth.device.header(Some(&auth.token));
        let body = profile.playback_request(&auth.user_id, item_id, start_ms, tracks);
        let answer = self
            .send(
                Method::POST,
                self.server.playback_info(item_id, &auth.user_id),
                header,
                Some(body),
            )
            .await?;
        let info: PlaybackInfo = parse(&answer)?;
        info.into_stream(&self.server, &auth.token)
    }

    async fn report(&self, url: Url, auth: &Auth, body: serde_json::Value) -> Result<(), Error> {
        let header = auth.device.header(Some(&auth.token));
        self.send(Method::POST, url, header, Some(body))
            .await
            .map(drop)
    }

    /// Tells the server playback started, so it shows in its dashboard.
    pub async fn playing(
        &self,
        auth: &Auth,
        item_id: &str,
        play_session: &str,
        at_ms: u64,
    ) -> Result<(), Error> {
        self.report(
            self.server.playing(),
            auth,
            report_body(item_id, play_session, at_ms, None),
        )
        .await
    }

    /// Saves the position, so playback resumes there on any device.
    pub async fn progress(
        &self,
        auth: &Auth,
        item_id: &str,
        play_session: &str,
        at_ms: u64,
        paused: bool,
    ) -> Result<(), Error> {
        self.report(
            self.server.progress(),
            auth,
            report_body(item_id, play_session, at_ms, Some(paused)),
        )
        .await
    }

    pub async fn stopped(
        &self,
        auth: &Auth,
        item_id: &str,
        play_session: &str,
        at_ms: u64,
    ) -> Result<(), Error> {
        self.report(
            self.server.stopped(),
            auth,
            report_body(item_id, play_session, at_ms, None),
        )
        .await
    }
}

fn report_body(
    item_id: &str,
    play_session: &str,
    at_ms: u64,
    paused: Option<bool>,
) -> serde_json::Value {
    let mut body = json!({
        "ItemId": item_id,
        "MediaSourceId": item_id,
        "PlaySessionId": play_session,
        "PositionTicks": ms_to_ticks(at_ms),
        "PlayMethod": "Transcode",
        "CanSeek": true,
    });
    if let Some(paused) = paused {
        body["IsPaused"] = paused.into();
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_progress_report_carries_ticks_and_pause_state() {
        let b = report_body("i1", "ps", 90_000, Some(true));
        assert_eq!(b["ItemId"], "i1");
        assert_eq!(b["PositionTicks"], 900_000_000u64);
        assert_eq!(b["IsPaused"], true);
        assert!(report_body("i1", "ps", 0, None).get("IsPaused").is_none());
    }
}
