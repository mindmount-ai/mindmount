//! The change feed websocket (`GET /v1/feed`). One `FeedConnection` is one socket: the server's
//! `hello` is its first message, and the caller decides what to do after a close or a refusal.

use std::collections::VecDeque;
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
    /// The arrival `message_arrived_at` gives the last message `next` returned.
    message_arrived_at: tokio::time::Instant,
    /// When `next` read the first message since the last `cursor` it returned; `None` until a
    /// message after that cursor is read.
    burst_started_at: Option<tokio::time::Instant>,
    /// From sending the upgrade request (TCP, TLS and the upgrade itself) to its answer.
    connect_round_trip: Duration,
    /// The pings not yet answered, oldest first, by number and send time. A pong answers its
    /// ping and every older one: a peer may answer only the last of several pings (RFC 6455).
    /// At most one per ping interval for the connection's life.
    unanswered_pings: VecDeque<(u64, tokio::time::Instant)>,
    /// Numbers each ping, so a pong is matched to the ping it answers.
    pings_sent: u64,
    /// Round trips of pings whose pong `next` read since `take_ping_round_trips`.
    ping_round_trips: Vec<Duration>,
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
        let started = tokio::time::Instant::now();
        let connected = tokio::time::timeout(timeout, connecting)
            .await
            .map_err(|_| ClientError::Timeout)?;
        match connected {
            Ok((socket, _)) => Ok(FeedConnection {
                socket,
                ended: false,
                last_heard: tokio::time::Instant::now(),
                message_arrived_at: tokio::time::Instant::now(),
                burst_started_at: None,
                connect_round_trip: started.elapsed(),
                unanswered_pings: VecDeque::new(),
                pings_sent: 0,
                ping_round_trips: Vec::new(),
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
    /// but refreshes `last_heard` and records the round trip (`take_ping_round_trips`).
    pub async fn ping(&mut self) -> Result<()> {
        self.pings_sent += 1;
        let number = self.pings_sent;
        self.unanswered_pings
            .push_back((number, tokio::time::Instant::now()));
        self.socket
            .send(Message::Ping(number.to_be_bytes().to_vec().into()))
            .await
            .map_err(feed_error)
    }

    /// The time from sending the upgrade request to its answer: TCP, TLS and the upgrade.
    /// Before any pong, the only measure of the network's round trip.
    pub fn connect_round_trip(&self) -> Duration {
        self.connect_round_trip
    }

    /// When the oldest ping not yet answered was sent: a round trip at least this long is
    /// under way, however many pings went out since. `None` when every ping was answered.
    pub fn ping_in_flight_since(&self) -> Option<std::time::Instant> {
        self.unanswered_pings
            .front()
            .map(|(_, sent_at)| sent_at.into_std())
    }

    /// The arrival of the last message `next` returned, at the earliest it can be told: when
    /// `next` read the first message since the previous `cursor` (or `hello`). The caller reads the next
    /// message only after handling the one before (a `lines` frame's kernel calls, say), so a
    /// cursor queued behind a large frame may sit read-ready long before it is read. A burst
    /// of one check (its lines, `confirmed`, `start_over`, cursor) thus counts from its first
    /// frame; an earlier arrival only makes trust shorter.
    pub fn message_arrived_at(&self) -> std::time::Instant {
        self.message_arrived_at.into_std()
    }

    /// The round trips, from sending a ping to reading its pong, of the pongs `next` read
    /// since the last call, oldest first.
    pub fn take_ping_round_trips(&mut self) -> Vec<Duration> {
        std::mem::take(&mut self.ping_round_trips)
    }

    /// A pong arrived: the round trip of the ping it answers; that ping and every older one
    /// are answered. A pong that matches no ping waiting changes nothing.
    fn pong(&mut self, payload: &[u8]) {
        let Some(answered) = self
            .unanswered_pings
            .iter()
            .position(|(number, _)| payload == number.to_be_bytes())
        else {
            return;
        };
        let (_, sent_at) = self.unanswered_pings[answered];
        self.unanswered_pings.drain(..=answered);
        self.ping_round_trips.push(sent_at.elapsed());
    }

    /// A message was read just now (`last_heard`): it arrived when its burst started. A cursor
    /// ends its check's burst; `hello`, sent alone at the connection's start, ends its own.
    fn arrived(&mut self, ends_burst: bool) {
        let started = *self.burst_started_at.get_or_insert(self.last_heard);
        self.message_arrived_at = started;
        if ends_burst {
            self.burst_started_at = None;
        }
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
                    let message =
                        serde_json::from_str(text.as_str()).map_err(decode_error::<ServerMessage>);
                    let ends_burst = matches!(
                        message,
                        Ok(ServerMessage::Cursor { .. } | ServerMessage::Hello { .. })
                    );
                    self.arrived(ends_burst);
                    return Some(message);
                }
                Message::Close(frame) => {
                    self.ended = true;
                    let code = frame.map(|frame| u16::from(frame.code));
                    return Some(Err(ClientError::FeedClosed { code }));
                }
                Message::Pong(payload) => self.pong(&payload),
                Message::Ping(_) => {}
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
