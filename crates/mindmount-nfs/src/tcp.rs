use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::context::RPCContext;
use crate::rpcwire::*;
use crate::transaction_tracker::TransactionTracker;
use crate::vfs::NFSFileSystem;

/// The wait after a first failed `accept`, doubled after each failure in a row.
const ACCEPT_RETRY_FIRST: Duration = Duration::from_millis(10);
/// The longest wait between two `accept` tries.
const ACCEPT_RETRY_CAP: Duration = Duration::from_secs(1);

/// A NFS Tcp Connection Handler
pub struct NFSTcpListener<T: NFSFileSystem + Send + Sync + 'static> {
    listener: TcpListener,
    port: u16,
    arcfs: Arc<T>,
    mount_signal: Option<mpsc::Sender<bool>>,
    export_name: Arc<String>,
    transaction_tracker: Arc<TransactionTracker>,
}

/// processes an established socket
async fn process_socket(mut socket: tokio::net::TcpStream, context: RPCContext) -> Result<(), anyhow::Error> {
    let (mut message_handler, mut socksend, mut msgrecvchan) = SocketMessageHandler::new(&context);
    let _ = socket.set_nodelay(true);

    tokio::spawn(async move {
        loop {
            if let Err(e) = message_handler.read().await {
                debug!("Message loop broken due to {:?}", e);
                break;
            }
        }
    });
    loop {
        tokio::select! {
            _ = socket.readable() => {
                let mut buf = [0; 128000];

                match socket.try_read(&mut buf) {
                    Ok(0) => {
                        return Ok(());
                    }
                    Ok(n) => {
                        let _ = socksend.write_all(&buf[..n]).await;
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        continue;
                    }
                    Err(e) => {
                        debug!("Message handling closed : {:?}", e);
                        return Err(e.into());
                    }
                }

            },
            reply = msgrecvchan.recv() => {
                match reply {
                    Some(Err(e)) => {
                        debug!("Message handling closed : {:?}", e);
                        return Err(e);
                    }
                    Some(Ok(msg)) => {
                        if let Err(e) = write_fragment(&mut socket, &msg).await {
                            error!("Write error {:?}", e);
                        }
                    }
                    None => {
                        return Err(anyhow::anyhow!("Unexpected socket context termination"));
                    }
                }
            }
        }
    }
}

pub trait NFSTcp: Send + Sync {
    /// Gets the true listening port. Useful if the bound port number is 0
    fn get_listen_port(&self) -> u16;

    /// Gets the true listening IP.
    fn get_listen_ip(&self) -> IpAddr;

    /// Sets a mount listener. A "true" signal will be sent on a mount
    /// and a "false" will be sent on an unmount
    fn set_mount_listener(&mut self, signal: mpsc::Sender<bool>);
}

impl<T: NFSFileSystem + Send + Sync + 'static> NFSTcpListener<T> {
    /// Binds to a ipstr of the form [ip address]:port. For instance
    /// "127.0.0.1:12000". fs is an instance of an implementation
    /// of NFSFileSystem.
    pub async fn bind(ipstr: &str, fs: T) -> io::Result<NFSTcpListener<T>> {
        let (ip, port) = ipstr
            .split_once(':')
            .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "IP Address must be of form ip:port"))?;
        let port = port
            .parse::<u16>()
            .map_err(|_| io::Error::new(io::ErrorKind::AddrNotAvailable, "Port not in range 0..=65535"))?;

        let listener = TcpListener::bind((ip, port)).await?;
        let port = listener.local_addr()?.port();
        info!("Listening on {ip}:{port}");
        Ok(NFSTcpListener {
            listener,
            port,
            arcfs: Arc::new(fs),
            mount_signal: None,
            export_name: Arc::from("/".to_string()),
            transaction_tracker: Arc::new(TransactionTracker::new(Duration::from_secs(60))),
        })
    }

    /// Sets an optional NFS export name.
    ///
    /// - `export_name`: The desired export name without slashes.
    ///
    /// Example: Name `foo` results in the export path `/foo`.
    /// Default path is `/` if not set.
    pub fn with_export_name<S: AsRef<str>>(&mut self, export_name: S) {
        self.export_name = Arc::new(format!("/{}", export_name.as_ref().trim_end_matches('/').trim_start_matches('/')))
    }

    /// Accepts and serves connections until `stop` completes, then returns and closes the
    /// port. Connections already accepted are served on until their client closes them. A
    /// failed `accept` never stops the listener (see `accept_retrying`).
    pub async fn handle_until(self, stop: impl Future<Output = ()> + Send) -> io::Result<()> {
        tokio::pin!(stop);
        loop {
            let (socket, peer) = tokio::select! {
                () = &mut stop => return Ok(()),
                accepted = accept_retrying(|| self.listener.accept()) => accepted,
            };
            let context = RPCContext {
                local_port: self.port,
                client_addr: peer.to_string(),
                auth: crate::rpc::auth_unix::default(),
                vfs: self.arcfs.clone(),
                mount_signal: self.mount_signal.clone(),
                export_name: self.export_name.clone(),
                transaction_tracker: self.transaction_tracker.clone(),
            };
            info!("Accepting connection from {}", context.client_addr);
            debug!("Accepting socket {:?} {:?}", socket, context);
            tokio::spawn(async move {
                let _ = process_socket(socket, context).await;
            });
        }
    }
}

/// The next connection. A failed `accept` (too many open files, a connection aborted
/// before it was taken) is logged and tried again after a wait that doubles up to a cap:
/// returning would leave the mount without a listener, and the client's next reconnect
/// would find none.
async fn accept_retrying<S, F, Fut>(mut accept: F) -> (S, std::net::SocketAddr)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = io::Result<(S, std::net::SocketAddr)>>,
{
    let mut wait = ACCEPT_RETRY_FIRST;
    loop {
        match accept().await {
            Ok(accepted) => return accepted,
            Err(error) => {
                warn!(%error, retry_in = ?wait, "accepting an NFS connection failed");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(ACCEPT_RETRY_CAP);
            },
        }
    }
}

impl<T: NFSFileSystem + Send + Sync + 'static> NFSTcp for NFSTcpListener<T> {
    /// Gets the true listening port. Useful if the bound port number is 0
    fn get_listen_port(&self) -> u16 {
        self.port
    }

    fn get_listen_ip(&self) -> IpAddr {
        let addr = self.listener.local_addr().unwrap();
        addr.ip()
    }

    /// Sets a mount listener. A "true" signal will be sent on a mount
    /// and a "false" will be sent on an unmount
    fn set_mount_listener(&mut self, signal: mpsc::Sender<bool>) {
        self.mount_signal = Some(signal);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::TcpStream;
    use tokio::sync::oneshot;

    use super::*;
    use crate::nfs_handlers::tests::FakeFs;

    const STOP_WAIT: Duration = Duration::from_secs(5);
    /// What `accept` fails with when the process is out of file descriptors (Linux and macOS).
    const EMFILE: i32 = 24;

    #[tokio::test]
    async fn a_failed_accept_is_tried_again() {
        let address: std::net::SocketAddr = "127.0.0.1:2049".parse().unwrap();
        let mut failures = vec![
            io::Error::from_raw_os_error(EMFILE),
            io::Error::from(io::ErrorKind::ConnectionAborted),
        ];
        let mut tries = 0;
        let accepted = tokio::time::timeout(
            STOP_WAIT,
            accept_retrying(|| {
                tries += 1;
                let next = failures.pop().map_or(Ok(("socket", address)), Err);
                std::future::ready(next)
            }),
        )
        .await
        .expect("accepts once the errors stop");
        assert_eq!(accepted, ("socket", address));
        assert_eq!(tries, 3);
    }

    #[tokio::test]
    async fn listener_stops_when_asked() {
        let listener = NFSTcpListener::bind("127.0.0.1:0", FakeFs::default()).await.unwrap();
        let address = format!("127.0.0.1:{}", listener.get_listen_port());
        let (stop, stopped) = oneshot::channel::<()>();
        let serving = tokio::spawn(listener.handle_until(async {
            let _ = stopped.await;
        }));
        TcpStream::connect(&address).await.expect("accepts while serving");

        stop.send(()).unwrap();
        let result = tokio::time::timeout(STOP_WAIT, serving)
            .await
            .expect("returns once stop completes");
        result.unwrap().unwrap();
        assert!(TcpStream::connect(&address).await.is_err(), "the port is closed after the stop");
    }
}
