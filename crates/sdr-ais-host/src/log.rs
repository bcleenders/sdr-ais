//! Position logger: connects to the guest's vsock log stream and writes to SQLite.
//!
//! Unlike `tap` and `proxy`, this subcommand parses JSON sent by the guest.
//! Lines are capped at `MAX_LINE_BYTES` so a misbehaving or compromised guest
//! cannot exhaust host memory by withholding newlines.

use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use ais_core::PositionData;

/// Upper bound on a single NDJSON position line from the guest.
/// A serialized `PositionData` is ~250 bytes; 4 KiB leaves generous headroom
/// while preventing unbounded buffering from an untrusted guest.
const MAX_LINE_BYTES: usize = 4 * 1024;

pub async fn run(uds_path: &str, guest_port: u32, db_path: &str) -> Result<()> {
    let conn = Connection::open(db_path)
        .with_context(|| format!("opening database {db_path}"))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS positions (
             id           INTEGER PRIMARY KEY,
             timestamp    TEXT    NOT NULL,
             mmsi         INTEGER NOT NULL,
             lat          REAL,
             lon          REAL,
             speed_kn     REAL,
             course_deg   REAL,
             heading      INTEGER,
             nav_status   TEXT,
             ship_name    TEXT,
             signal_level REAL NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_positions_mmsi ON positions (mmsi);
         CREATE INDEX IF NOT EXISTS idx_positions_ts   ON positions (timestamp);",
    )?;

    eprintln!("log: database {db_path}");

    let mut reader = connect_vsock(uds_path, guest_port).await?;
    eprintln!("log: connected to guest vsock port {guest_port}");

    let mut line = String::new();
    let mut count: u64 = 0;

    while read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES).await? > 0 {
        let pos: PositionData = match serde_json::from_str(&line) {
            Ok(p) => p,
            Err(_) => continue,
        };

        conn.execute(
            "INSERT INTO positions (timestamp, mmsi, lat, lon, speed_kn, course_deg, heading, nav_status, ship_name, signal_level)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                pos.timestamp,
                pos.mmsi,
                pos.lat,
                pos.lon,
                pos.speed_kn,
                pos.course_deg,
                pos.heading,
                pos.nav_status,
                pos.ship_name,
                pos.signal_level,
            ],
        )?;

        count += 1;
        if count.is_multiple_of(1000) {
            eprintln!("log: {count} positions recorded");
        }
    }

    Ok(())
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: usize,
) -> Result<usize> {
    buf.clear();
    let n = reader.take((max_bytes + 1) as u64).read_line(buf).await?;
    if n > max_bytes {
        bail!("line exceeded {max_bytes} bytes");
    }
    Ok(n)
}

async fn connect_vsock(uds_path: &str, guest_port: u32) -> Result<BufReader<UnixStream>> {
    let mut vsock = UnixStream::connect(uds_path)
        .await
        .with_context(|| format!("connecting to {uds_path}"))?;

    vsock
        .write_all(format!("CONNECT {guest_port}\n").as_bytes())
        .await
        .context("sending CONNECT")?;

    let mut reader = BufReader::new(vsock);
    let mut response = String::new();
    let n = read_bounded_line(&mut reader, &mut response, MAX_LINE_BYTES)
        .await
        .context("reading handshake response")?;

    if n == 0 {
        bail!("guest closed the socket: nothing listening on port {guest_port}");
    }
    if !response.starts_with("OK ") {
        bail!("unexpected handshake response: {:?}", response.trim());
    }

    Ok(reader)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn read_bounded_line_accepts_normal_lines_and_eof() {
        let mut reader = BufReader::new(&b"{\"mmsi\":1}\n{\"mmsi\":2}\n"[..]);
        let mut line = String::new();

        assert!(read_bounded_line(&mut reader, &mut line, 64).await.unwrap() > 0);
        assert_eq!(line, "{\"mmsi\":1}\n");

        assert!(read_bounded_line(&mut reader, &mut line, 64).await.unwrap() > 0);
        assert_eq!(line, "{\"mmsi\":2}\n");

        assert_eq!(read_bounded_line(&mut reader, &mut line, 64).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn read_bounded_line_rejects_oversized_line() {
        let payload = vec![b'a'; 128];
        let mut reader = BufReader::new(payload.as_slice());
        let mut line = String::new();

        let err = read_bounded_line(&mut reader, &mut line, 64)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exceeded 64 bytes"));
    }
}
