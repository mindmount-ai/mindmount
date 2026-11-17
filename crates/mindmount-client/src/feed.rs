//! The change feed websocket (`GET /v1/feed`). One `FeedConnection` is one socket: the server's
//! `hello` is its first message, and the caller decides what to do after a close or a refusal.

use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use mindmount_proto::feed::{MountMessage, ServerMessage};
use mindmount_proto::wire::routes;
use reqwest::Method;
use rustls::crypto::aws_lc_rs;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::auth::AuthState;
use crate::error::{ClientError, Result};
use crate::transport::{Client, decode_error};

/// How long `close` waits for the server's answer to a close frame.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// An open change feed socket.
pub struct FeedConnection {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    /// Set once the stream has ended, so `next` stays `None`.
    ended: bool,
    /// When `next` last read a frame of any kind, a pong included.
    last_heard: tokio::time::Instant,
}

impl Client {
    /// Opens the feed with the client's own authentication. A refused upgrade is the server's
    /// error as for any call: `503` (`ErrorCode::Unavailable`) when the instance is draining or
    /// full, `401` for a bad token. The server's `hello` is then the first message of `next`.
    pub async fn open_feed(&self) -> Result<FeedConnection> {
        let mut http = self.request(Method::GET, routes::FEED).build()?;
        AuthState::new(self.token_file.as_deref()).apply(&mut http)?;

        let url = http.url().as_str().replacen("http", "ws", 1);
        let mut request = url.into_client_request().map_err(feed_error)?;
        for (name, value) in http.headers() {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_str().as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            ) {
                request.headers_mut().insert(name, value);
            }
        }

        let connector = Connector::Rustls(Arc::new(tls_config()?));
        let connecting =
            tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector));
        let timeout = self.config.connect_timeout + self.config.request_timeout;
        let connected = tokio::time::timeout(timeout, connecting)
            .await
            .map_err(|_| ClientError::Timeout)?;
        match connected {
            Ok((socket, _)) => Ok(FeedConnection {
                socket,
                ended: false,
                last_heard: tokio::time::Instant::now(),
            }),
            Err(tungstenite::Error::Http(response)) => {
                let body = response.body().as_deref().unwrap_or_default();
                Err(ClientError::from_response(
                    reqwest::StatusCode::from_u16(response.status().as_u16())
                        .unwrap_or(reqwest::StatusCode::BAD_GATEWAY),
                    body,
                ))
            }
            Err(error) => Err(feed_error(error)),
        }
    }
}

/// Trusts the same roots as reqwest 0.13's default: rustls with the platform verifier (the
/// system's certificate store), so a box that works for the HTTP client works for the feed.
fn tls_config() -> Result<rustls::ClientConfig> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(BuilderVerifierExt::with_platform_verifier)
        .map_err(|error| feed_error(tungstenite::Error::Tls(error.into())))?;
    Ok(builder.with_no_client_auth())
}

fn feed_error(error: tungstenite::Error) -> ClientError {
    ClientError::Feed(Box::new(error))
}

impl FeedConnection {
    pub async fn send(&mut self, message: MountMessage) -> Result<()> {
        let text = serde_json::to_string(&message).expect("a mount message is JSON");
        self.socket
            .send(Message::text(text))
            .await
            .map_err(feed_error)
    }

    /// Sends a websocket ping; the server's pong is read by `next`, which does not return it
    /// but refreshes `last_heard`.
    pub async fn ping(&mut self) -> Result<()> {
        self.socket
            .send(Message::Ping(Default::default()))
            .await
            .map_err(feed_error)
    }

    /// When `next` last read a frame from the server, of any kind (pongs included): a caller
    /// tells a live connection from a silent one by it.
    pub fn last_heard(&self) -> tokio::time::Instant {
        self.last_heard
    }

    /// The next server message. `None` once the feed has ended. A close frame is one
    /// `Err(ClientError::FeedClosed { code })` first (the code tells a drain, 1001, from a
    /// refusal to keep up, 1013, or an expired token, 1008); a lost socket is one
    /// `Err(ClientError::Feed)`. A frame that is not a `ServerMessage` is an error too, and the
    /// mount closes with 1002.
    pub async fn next(&mut self) -> Option<Result<ServerMessage>> {
        if self.ended {
            return None;
        }
        loop {
            let frame = match self.socket.next().await {
                None => {
                    self.ended = true;
                    return None;
                }
                Some(Err(error)) => {
                    self.ended = true;
                    return Some(Err(feed_error(error)));
                }
                Some(Ok(frame)) => frame,
            };
            self.last_heard = tokio::time::Instant::now();
            match frame {
                Message::Text(text) => {
                    return Some(
                        serde_json::from_str(text.as_str()).map_err(decode_error::<ServerMessage>),
                    );
                }
                Message::Close(frame) => {
                    self.ended = true;
                    let code = frame.map(|frame| u16::from(frame.code));
                    return Some(Err(ClientError::FeedClosed { code }));
                }
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Binary(_) | Message::Frame(_) => {
                    return Some(Err(ClientError::FeedProtocol));
                }
            }
        }
    }

    /// Closes with `code` and waits briefly for the server's close frame. After the server's
    /// own close frame (`next` returned `FeedClosed`), it sends tungstenite's reply instead,
    /// which echoes the server's code: a close message cannot be sent once closing started.
    pub async fn close(mut self, code: u16) {
        if self.ended {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, SinkExt::close(&mut self.socket)).await;
            return;
        }
        let frame = CloseFrame {
            code: code.into(),
            reason: "".into(),
        };
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.socket.close(Some(frame))).await;
    }
}
