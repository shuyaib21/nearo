//! TLS as KDE Connect uses it: both sides present a self-signed certificate,
//! and trust comes from pinning the peer's at pairing, not from a CA.

use openssl::ssl::{Ssl, SslContext, SslContextBuilder, SslMethod, SslOptions, SslSessionCacheMode, SslVerifyMode, SslVersion};
use openssl::x509::X509;
use std::pin::Pin;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_openssl::SslStream;

use crate::identity::{AnyResult, Identity};

#[derive(Clone, Copy, PartialEq)]
pub enum Role {
    Server,
    Client,
}

pub fn context(identity: &Identity) -> AnyResult<SslContext> {
    let mut builder = SslContextBuilder::new(SslMethod::tls())?;
    builder.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    builder.set_certificate(&identity.certificate)?;
    builder.set_private_key(&identity.key)?;
    // The certificate is required here and checked against the pinned one by the caller.
    builder.set_verify_callback(SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT, |_, _| true);
    // A resumed session would skip the certificate exchange.
    builder.set_session_cache_mode(SslSessionCacheMode::OFF);
    builder.set_options(SslOptions::NO_TICKET);
    Ok(builder.build())
}

/// Encrypts a socket and returns it with the certificate the peer proved it owns.
pub async fn handshake(context: &SslContext, socket: TcpStream, role: Role, limit: Duration) -> AnyResult<(SslStream<TcpStream>, X509)> {
    let mut stream = SslStream::new(Ssl::new(context)?, socket)?;
    let negotiation = async {
        match role {
            Role::Server => Pin::new(&mut stream).accept().await,
            Role::Client => Pin::new(&mut stream).connect().await,
        }
    };
    tokio::time::timeout(limit, negotiation).await.map_err(|_| "the TLS handshake timed out")??;
    let certificate = stream.ssl().peer_certificate().ok_or("the peer sent no certificate")?;
    Ok((stream, certificate))
}

/// Notices within seconds that a phone has left the network.
pub fn detect_dead_peer(socket: &TcpStream) {
    let socket = socket2::SockRef::from(socket);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(5))
        .with_interval(Duration::from_secs(2))
        .with_retries(3);
    let _ = socket.set_tcp_keepalive(&keepalive);
    let _ = socket.set_tcp_user_timeout(Some(Duration::from_secs(15)));
    let _ = socket.set_nodelay(true);
}
