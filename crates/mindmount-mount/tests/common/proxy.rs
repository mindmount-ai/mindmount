//! A TCP forwarder between the mount and the test server that a test can break. The mode is
//! checked on every chunk a client sends, not only when a connection opens, so a pooled
//! keep-alive connection obeys a mode set after it was opened.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mindmount_client::reqwest::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};

const FORWARD_CHUNK_BYTES: usize = 64 * 1024;
/// How often a held request checks whether its mode changed.
const HOLD_POLL: Duration = Duration::from_millis(10);
const HEADERS_END: &[u8] = b"\r\n\r\n";
const LAST_CHUNK: &[u8] = b"0\r\n\r\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Forward to the server.
    Pass,
    /// Close the connection instead of forwarding a request (server down).
    Refuse,
    /// Hold the request forever without forwarding it (server hung).
    Hang,
    /// Forward the request, let the server finish it, then close the connection before any
    /// of the response reaches the client (a lost response).
    DropResponse,
    /// Hold the request until the mode changes, then act on the new mode.
    Hold,
    /// Read the whole request without forwarding it and answer this status with an empty
    /// body, so the client sees the status, not a reset.
    Answer(StatusCode),
}

pub struct Proxy {
    pub url: String,
    mode: Arc<Mutex<Mode>>,
    heads: Arc<Mutex<Vec<String>>>,
    client_bytes: Arc<AtomicU64>,
}

impl Proxy {
    pub async fn start(upstream: &str) -> Proxy {
        let upstream = upstream.trim_start_matches("http://").to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mode = Arc::new(Mutex::new(Mode::Pass));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let client_bytes = Arc::new(AtomicU64::new(0));
        let (shared, recorded, counted) = (mode.clone(), heads.clone(), client_bytes.clone());
        tokio::spawn(async move {
            loop {
                let Ok((inbound, _)) = listener.accept().await else {
                    return;
                };
                let heads = HeadRecorder::new(recorded.clone());
                let forwarded = Forwarded {
                    heads,
                    bytes: counted.clone(),
                };
                tokio::spawn(serve(inbound, upstream.clone(), shared.clone(), forwarded));
            }
        });
        Proxy {
            url,
            mode,
            heads,
            client_bytes,
        }
    }

    pub fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    /// The head (request line and headers, lowercased) of every request forwarded so far.
    pub fn request_heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }

    /// The bytes forwarded from the mount to the server so far, headers included: what the
    /// mount sent over the network.
    pub fn client_bytes(&self) -> u64 {
        self.client_bytes.load(Ordering::SeqCst)
    }
}

/// What a connection records of the requests it forwards.
struct Forwarded {
    heads: HeadRecorder,
    bytes: Arc<AtomicU64>,
}

/// Where a connection's request stream is: in a head, or in a body of either framing.
enum Framing {
    Head,
    Length(usize),
    Chunked,
}

/// Records the head of each request a connection forwards, skipping each body by its
/// `Content-Length` or up to its last chunk.
struct HeadRecorder {
    heads: Arc<Mutex<Vec<String>>>,
    pending: Vec<u8>,
    framing: Framing,
}

impl HeadRecorder {
    fn new(heads: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            heads,
            pending: Vec::new(),
            framing: Framing::Head,
        }
    }

    fn forwarded(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            match &mut self.framing {
                Framing::Head => {
                    self.pending.extend_from_slice(bytes);
                    let Some(end) = find(&self.pending, HEADERS_END) else {
                        return;
                    };
                    let head_len = end + HEADERS_END.len();
                    let head = String::from_utf8_lossy(&self.pending[..head_len]).to_lowercase();
                    let rest = self.pending.split_off(head_len);
                    self.framing = if head.contains("transfer-encoding: chunked") {
                        Framing::Chunked
                    } else {
                        Framing::Length(content_length(&head))
                    };
                    self.heads.lock().unwrap().push(head);
                    self.pending.clear();
                    self.forwarded(&rest);
                    return;
                }
                Framing::Length(left) => {
                    let taken = (*left).min(bytes.len());
                    *left -= taken;
                    bytes = &bytes[taken..];
                    if *left == 0 {
                        self.framing = Framing::Head;
                    }
                }
                Framing::Chunked => {
                    self.pending.extend_from_slice(bytes);
                    let Some(end) = find(&self.pending, LAST_CHUNK) else {
                        let keep = self.pending.len().saturating_sub(LAST_CHUNK.len());
                        self.pending.drain(..keep);
                        return;
                    };
                    let rest = self.pending.split_off(end + LAST_CHUNK.len());
                    self.pending.clear();
                    self.framing = Framing::Head;
                    self.forwarded(&rest);
                    return;
                }
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn content_length(head: &str) -> usize {
    head.lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

async fn serve(
    inbound: TcpStream,
    upstream: String,
    mode: Arc<Mutex<Mode>>,
    mut forwarded: Forwarded,
) {
    let Ok(outbound) = TcpStream::connect(&upstream).await else {
        return;
    };
    let (mut client_rx, client_tx) = inbound.into_split();
    let (mut server_rx, mut server_tx) = outbound.into_split();
    let client_tx = Arc::new(tokio::sync::Mutex::new(client_tx));
    let answer_tx = client_tx.clone();
    let lose_response = Arc::new(AtomicBool::new(false));
    let lose = lose_response.clone();
    let requests = async move {
        let mut chunk = vec![0u8; FORWARD_CHUNK_BYTES];
        loop {
            let read = client_rx.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                return;
            }
            let mut current = *mode.lock().unwrap();
            while current == Mode::Hold {
                tokio::time::sleep(HOLD_POLL).await;
                current = *mode.lock().unwrap();
            }
            match current {
                Mode::Pass => {}
                Mode::Refuse => return,
                Mode::Hang => std::future::pending::<()>().await,
                Mode::DropResponse => lose.store(true, Ordering::SeqCst),
                Mode::Hold => unreachable!("waited out above"),
                Mode::Answer(status) => {
                    answer(status, chunk[..read].to_vec(), &mut client_rx, &answer_tx).await;
                    return;
                }
            }
            forwarded.heads.forwarded(&chunk[..read]);
            forwarded.bytes.fetch_add(read as u64, Ordering::SeqCst);
            if server_tx.write_all(&chunk[..read]).await.is_err() {
                // The server closed after answering without reading the whole body: the rest
                // is read and dropped, so the client gets that answer, not a reset.
                while client_rx.read(&mut chunk).await.is_ok_and(|read| read > 0) {}
                return;
            }
        }
    };
    let responses = async move {
        let mut chunk = vec![0u8; FORWARD_CHUNK_BYTES];
        loop {
            let read = server_rx.read(&mut chunk).await.unwrap_or(0);
            // The server answered, so it finished the request; the client never hears it.
            if lose_response.load(Ordering::SeqCst) {
                return ServerSide::Lost;
            }
            if read == 0 {
                // The server closed its side, as a server that answers before reading a whole
                // body does: the client is told so, and may still finish sending.
                let _ = client_tx.lock().await.shutdown().await;
                return ServerSide::Closed;
            }
            if client_tx
                .lock()
                .await
                .write_all(&chunk[..read])
                .await
                .is_err()
            {
                return ServerSide::Lost;
            }
        }
    };
    // Either direction ending drops both halves of both connections, except that a server
    // closing its side waits for the client's request to end, as a TCP half-close does.
    tokio::pin!(requests);
    tokio::select! {
        () = &mut requests => {}
        ended = responses => {
            if ended == ServerSide::Closed {
                requests.await;
            }
        }
    }
}

/// How the server's side of a forwarded connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerSide {
    /// It closed its side after its last answer.
    Closed,
    /// Its answer was dropped, or could not reach the client: both connections go.
    Lost,
}

/// Reads the rest of the request that starts with `received` (its headers, then a
/// `Content-Length` or chunked body), then answers `status` and closes.
async fn answer(
    status: StatusCode,
    mut received: Vec<u8>,
    client_rx: &mut OwnedReadHalf,
    client_tx: &tokio::sync::Mutex<OwnedWriteHalf>,
) {
    let mut chunk = vec![0u8; FORWARD_CHUNK_BYTES];
    while !request_complete(&received) {
        let read = client_rx.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            return;
        }
        received.extend_from_slice(&chunk[..read]);
    }
    let reply = format!(
        "HTTP/1.1 {} {}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("")
    );
    let _ = client_tx.lock().await.write_all(reply.as_bytes()).await;
}

fn request_complete(received: &[u8]) -> bool {
    let Some(headers_end) = received
        .windows(HEADERS_END.len())
        .position(|window| window == HEADERS_END)
    else {
        return false;
    };
    let headers = String::from_utf8_lossy(&received[..headers_end]).to_ascii_lowercase();
    let body = &received[headers_end + HEADERS_END.len()..];
    if headers.contains("transfer-encoding: chunked") {
        return body.ends_with(LAST_CHUNK);
    }
    body.len() >= content_length(&headers)
}
