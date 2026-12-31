//! Files and images. They travel on their own encrypted connection: the
//! sender announces a port in a normal packet, listens there as the TLS
//! server, and the receiver connects and reads exactly the announced size.

use openssl::ssl::SslContext;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::tls::{self, Role};

const PORTS: std::ops::RangeInclusive<u16> = 1739..=1764;
const CONNECT_LIMIT: Duration = Duration::from_secs(30);
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(20);
const STALL_LIMIT: Duration = Duration::from_secs(60);
const CHUNK: usize = 64 * 1024;

#[derive(Debug)]
pub enum Failure {
    /// The other side never connected; worth announcing again.
    NotPickedUp,
    Other(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPickedUp => write!(f, "The device didn’t pick up the file."),
            Self::Other(message) => write!(f, "{message}"),
        }
    }
}

fn failure(error: impl std::fmt::Display) -> Failure {
    Failure::Other(format!("The transfer stopped: {error}."))
}

pub async fn listen() -> Result<(TcpListener, u16), Failure> {
    for port in PORTS {
        if let Ok(listener) = TcpListener::bind(("0.0.0.0", port)).await {
            return Ok((listener, port));
        }
    }
    Err(Failure::Other("No free port for the transfer (1739 to 1764).".into()))
}

/// Serves `file` to the paired device once it connects.
pub async fn send(
    context: &SslContext,
    listener: TcpListener,
    fingerprint: &str,
    file: &Path,
    size: i64,
    mut progress: impl FnMut(i64),
) -> Result<(), Failure> {
    let (socket, _) = tokio::time::timeout(CONNECT_LIMIT, listener.accept()).await.map_err(|_| Failure::NotPickedUp)?.map_err(failure)?;
    drop(listener);
    let (mut stream, certificate) = tls::handshake(context, socket, Role::Server, HANDSHAKE_LIMIT).await.map_err(failure)?;
    if crate::identity::fingerprint(&certificate) != fingerprint {
        return Err(Failure::Other("Another device tried to fetch the file.".into()));
    }
    let mut source = tokio::fs::File::open(file).await.map_err(failure)?;
    let mut buffer = vec![0u8; CHUNK];
    let mut sent = 0i64;
    while sent < size {
        let want = CHUNK.min((size - sent) as usize);
        let count = source.read(&mut buffer[..want]).await.map_err(failure)?;
        if count == 0 {
            return Err(Failure::Other("The file became shorter while it was being sent.".into()));
        }
        tokio::time::timeout(STALL_LIMIT, stream.write_all(&buffer[..count])).await.map_err(|_| failure("the device stopped responding"))?.map_err(failure)?;
        sent += count as i64;
        progress(sent);
    }
    // Let the device read the last bytes before the socket goes away.
    let finish = async {
        stream.shutdown().await?;
        let mut rest = [0u8; 64];
        while stream.read(&mut rest).await? > 0 {}
        Ok::<_, std::io::Error>(())
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), finish).await;
    Ok(())
}

/// Fetches an announced payload into a temporary file the caller must move or delete.
pub async fn receive(
    context: &SslContext,
    host: &str,
    port: u16,
    size: i64,
    fingerprint: &str,
    mut progress: impl FnMut(i64),
) -> Result<PathBuf, Failure> {
    let folder = crate::paths::cache().join("incoming");
    crate::paths::private_dir(&folder).map_err(failure)?;
    let destination = folder.join(crate::util::token(12));
    let transfer = async {
        let socket = tokio::time::timeout(CONNECT_LIMIT, TcpStream::connect((host, port)))
            .await
            .map_err(|_| failure("the device didn’t answer"))?
            .map_err(failure)?;
        let (mut stream, certificate) = tls::handshake(context, socket, Role::Client, HANDSHAKE_LIMIT).await.map_err(failure)?;
        if crate::identity::fingerprint(&certificate) != fingerprint {
            return Err(Failure::Other("The file came from a different device than the paired one.".into()));
        }
        let mut output = tokio::fs::File::create(&destination).await.map_err(failure)?;
        let mut buffer = vec![0u8; CHUNK];
        let mut received = 0i64;
        while received < size {
            let want = CHUNK.min((size - received) as usize);
            let count = tokio::time::timeout(STALL_LIMIT, stream.read(&mut buffer[..want]))
                .await
                .map_err(|_| failure("the device stopped responding"))?
                .map_err(failure)?;
            if count == 0 {
                return Err(Failure::Other(format!("The transfer ended early, after {}.", crate::util::file_size(received))));
            }
            output.write_all(&buffer[..count]).await.map_err(failure)?;
            received += count as i64;
            progress(received);
        }
        output.flush().await.map_err(failure)?;
        Ok(())
    };
    match transfer.await {
        Ok(()) => Ok(destination),
        Err(error) => {
            let _ = std::fs::remove_file(&destination);
            Err(error)
        }
    }
}
