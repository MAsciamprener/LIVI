// SPDX-FileCopyrightText: 2026 MAsciamprener
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

//! Hands Jellyfin's streams to GStreamer over plain HTTP on loopback.
//!
//! The bundled GStreamer has no GIO TLS module, so its HTTP source fails on
//! any `https://` address. The core speaks TLS, so it fetches each playlist
//! and segment for GStreamer. HLS playlists link their parts relatively,
//! so those come back through the relay too.
//!
//! Only 127.0.0.1 is served, every path starts with a random secret, and
//! requests only go on to the signed-in server.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use livi_jellyfin::Server;
use livi_output_proto::redact::redact;

pub struct Relay {
    port: u16,
    shared: Arc<Shared>,
}

struct Shared {
    secret: String,
    server: RwLock<Option<Server>>,
    http: reqwest::Client,
}

/// Headers GStreamer needs to size, seek and type what it gets.
const PASSED_ON: [header::HeaderName; 4] = [
    header::CONTENT_TYPE,
    header::CONTENT_LENGTH,
    header::CONTENT_RANGE,
    header::ACCEPT_RANGES,
];

impl Relay {
    pub async fn start(secret: String) -> std::io::Result<Self> {
        // No total timeout: a segment may take a while on a slow hotspot,
        // but a stalled one should not hang forever.
        let http = crate::http::builder()
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(20))
            .build()
            .map_err(std::io::Error::other)?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Shared {
            secret,
            server: RwLock::new(None),
            http,
        });
        let app = axum::Router::new()
            .fallback(relay)
            .with_state(shared.clone());
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                eprintln!("[jellyfin] relay stopped: {e}");
            }
        });
        Ok(Self { port, shared })
    }

    /// The loopback address that relays `remote`, an address on `server`;
    /// `None` when `remote` is somewhere else.
    pub fn local(&self, server: &Server, remote: &str) -> Option<String> {
        let rest = remote.strip_prefix(server.url().as_str())?;
        *self
            .shared
            .server
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(server.clone());
        Some(format!(
            "http://127.0.0.1:{}/{}/{rest}",
            self.port, self.shared.secret
        ))
    }
}

async fn relay(State(s): State<Arc<Shared>>, req: Request) -> Response {
    let prefix = format!("/{}/", s.secret);
    let Some(rest) = req.uri().path().strip_prefix(&prefix) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let head = match *req.method() {
        Method::GET => false,
        Method::HEAD => true,
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    let server = s.server.read().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(server) = server else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(mut url) = server.url().join(rest) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    url.set_query(req.uri().query());
    if url.origin() != server.url().origin() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut ask = if head {
        s.http.head(url)
    } else {
        s.http.get(url)
    };
    if let Some(range) = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
    {
        ask = ask.header(header::RANGE.as_str(), range);
    }
    let res = match ask.send().await {
        Ok(res) => res,
        Err(e) => {
            let why = livi_jellyfin::Error::network(&e.without_url());
            eprintln!("[jellyfin] relay: {}", redact(&why.to_string()));
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    let mut out = Response::builder().status(res.status().as_u16());
    for name in PASSED_ON {
        if let Some(v) = res.headers().get(name.as_str()) {
            out = out.header(name, v.as_bytes());
        }
    }
    let body = futures_util::stream::unfold(Some(res), |res| async move {
        let mut res = res?;
        match res.chunk().await {
            Ok(Some(bytes)) => Some((Ok::<_, reqwest::Error>(bytes), Some(res))),
            Ok(None) => None,
            Err(e) => Some((Err(e), None)),
        }
    });
    out.body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

#[cfg(test)]
mod tests {
    use axum::extract::Query;
    use axum::http::HeaderMap;
    use axum::routing::get;

    use super::*;

    /// A stand-in Jellyfin: a master playlist that links its part
    /// relatively, and the part, which echoes the query and the range.
    async fn upstream() -> Server {
        let app =
            axum::Router::new()
                .route(
                    "/jf/videos/1/master.m3u8",
                    get(|| async {
                        (
                            [(header::CONTENT_TYPE, "application/x-mpegURL")],
                            "main.m3u8?ApiKey=k\n",
                        )
                    }),
                )
                .route(
                    "/jf/videos/1/main.m3u8",
                    get(
                        |Query(q): Query<std::collections::HashMap<String, String>>,
                         h: HeaderMap| async move {
                            let range = h
                                .get(header::RANGE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("-")
                                .to_owned();
                            (
                                StatusCode::PARTIAL_CONTENT,
                                format!("{} {range}", q.get("ApiKey").map_or("-", String::as_str)),
                            )
                        },
                    ),
                );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Server::parse(&format!("http://127.0.0.1:{port}/jf")).unwrap()
    }

    #[tokio::test]
    async fn a_stream_and_its_relative_parts_come_through_the_relay() {
        let server = upstream().await;
        let relay = Relay::start("s3cret".into()).await.unwrap();
        let remote = server.url().join("videos/1/master.m3u8?ApiKey=k").unwrap();
        let local = relay.local(&server, remote.as_str()).unwrap();
        assert!(local.starts_with("http://127.0.0.1:"), "{local}");
        assert!(
            local.ends_with("/s3cret/videos/1/master.m3u8?ApiKey=k"),
            "{local}"
        );

        let http = reqwest::Client::new();
        let master = http.get(&local).send().await.unwrap();
        assert_eq!(master.status(), 200);
        assert_eq!(
            master.headers()[header::CONTENT_TYPE.as_str()],
            "application/x-mpegURL"
        );
        assert_eq!(master.text().await.unwrap(), "main.m3u8?ApiKey=k\n");

        // GStreamer resolves the playlist's link against the local address.
        let part = local.replace("master.m3u8", "main.m3u8");
        let res = http
            .get(&part)
            .header(header::RANGE.as_str(), "bytes=0-9")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 206);
        assert_eq!(res.text().await.unwrap(), "k bytes=0-9");
    }

    #[tokio::test]
    async fn the_relay_serves_only_its_secret_and_its_server() {
        let server = upstream().await;
        let relay = Relay::start("s3cret".into()).await.unwrap();
        let elsewhere = Server::parse("https://elsewhere.example").unwrap();
        assert_eq!(
            relay.local(
                &elsewhere,
                server.url().join("videos/1/master.m3u8").unwrap().as_str()
            ),
            None
        );
        let local = relay
            .local(
                &server,
                server.url().join("videos/1/master.m3u8").unwrap().as_str(),
            )
            .unwrap();

        let http = reqwest::Client::new();
        let guessed = local.replace("s3cret", "guess");
        assert_eq!(http.get(&guessed).send().await.unwrap().status(), 404);
        let posted = http.post(&local).send().await.unwrap();
        assert_eq!(posted.status(), 405);
        let away = local.replace("videos/1/master.m3u8", "//elsewhere.example/x");
        assert_ne!(http.get(&away).send().await.unwrap().status(), 200);
    }
}
