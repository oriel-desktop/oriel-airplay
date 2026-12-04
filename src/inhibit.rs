//! Keeps the screen on during a cast: a screen that goes dark, or a
//! session that locks, would go dark on the big screen as well. It is
//! held on the compositor's own socket, and oriel lets go of it when
//! the connection ends, so all there is to do afterwards is drop this.

use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

pub struct Inhibition {
    _connection: UnixStream,
}

/// Asks for the screen to stay on. A cast goes ahead without it: there
/// may be no compositor socket when this runs under something else.
pub async fn hold(why: &str) -> Option<Inhibition> {
    let path = std::env::var_os("ORIEL_SOCKET")?;
    let mut connection = UnixStream::connect(path).await.ok()?;
    let request = serde_json::json!({"do": "inhibit", "who": "oriel-airplay", "why": why});
    let line = format!("{request}\n");
    connection.write_all(line.as_bytes()).await.ok()?;
    Some(Inhibition {
        _connection: connection,
    })
}
