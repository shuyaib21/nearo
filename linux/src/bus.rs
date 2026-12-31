//! The user's D-Bus session.

use tokio::sync::OnceCell;

static SESSION: OnceCell<Option<zbus::Connection>> = OnceCell::const_new();

/// The shared connection, or nothing when there is no desktop session bus.
pub async fn session() -> Option<&'static zbus::Connection> {
    let connect = || async {
        match zbus::Connection::session().await {
            Ok(connection) => Some(connection),
            Err(error) => {
                crate::log!("[D-Bus] No session bus: {error}");
                None
            }
        }
    };
    SESSION.get_or_init(connect).await.as_ref()
}
