//! A TCP forwarder between the mount and the test server that a test can break. The mode is
//! checked on every chunk a client sends, not only when a connection opens, so a pooled
//! keep-alive connection obeys a mode set after it was opened.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const FORWARD_CHUNK_BYTES: usize = 64 * 1024;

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
}

pub struct Proxy {
    pub url: String,
    mode: Arc<Mutex<Mode>>,
}

impl Proxy {
    pub async fn start(upstream: &str) -> Proxy {
        let upstream = upstream.trim_start_matches("http://").to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mode = Arc::new(Mutex::new(Mode::Pass));
        let shared = mode.clone();
        tokio::spawn(async move {
            loop {
                let Ok((inbound, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(serve(inbound, upstream.clone(), shared.clone()));
            }
        });
        Proxy { url, mode }
    }

    pub fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }
}

async fn serve(inbound: TcpStream, upstream: String, mode: Arc<Mutex<Mode>>) {
    let Ok(outbound) = TcpStream::connect(&upstream).await else {
        return;
    };
    let (mut client_rx, mut client_tx) = inbound.into_split();
    let (mut server_rx, mut server_tx) = outbound.into_split();
    let lose_response = Arc::new(AtomicBool::new(false));
    let lose = lose_response.clone();
    let requests = async move {
        let mut chunk = vec![0u8; FORWARD_CHUNK_BYTES];
        loop {
            let read = client_rx.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                return;
            }
            let current = *mode.lock().unwrap();
            match current {
                Mode::Pass => {}
                Mode::Refuse => return,
                Mode::Hang => std::future::pending::<()>().await,
                Mode::DropResponse => lose.store(true, Ordering::SeqCst),
            }
            if server_tx.write_all(&chunk[..read]).await.is_err() {
                return;
            }
        }
    };
    let responses = async move {
        let mut chunk = vec![0u8; FORWARD_CHUNK_BYTES];
        loop {
            let read = server_rx.read(&mut chunk).await.unwrap_or(0);
            // The server answered, so it finished the request; the client never hears it.
            if read == 0 || lose_response.load(Ordering::SeqCst) {
                return;
            }
            if client_tx.write_all(&chunk[..read]).await.is_err() {
                return;
            }
        }
    };
    // Either direction ending drops both halves of both connections.
    tokio::select! {
        () = requests => {}
        () = responses => {}
    }
}
