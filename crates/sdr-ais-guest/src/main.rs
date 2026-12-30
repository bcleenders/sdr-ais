//! Sandboxed AIS decoder + API server.
//!
//! Runs as PID 1 inside a Firecracker microVM that has:
//!   * no network interface (only virtio-vsock),
//!   * a read-only root filesystem,
//!   * no shell, no libc userland, no other executable.
//!
//! Raw 288 kHz CU8 I/Q arrives from the host over vsock; demodulation, AIS
//! decoding and HTTP all happen in here. See README.md for the full topology.

mod api;
mod boot;
mod listener;

use std::collections::HashSet;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::time::Duration;

use ais_core::{AIS_SAMPLE_RATE, OutlierFilter, extract_position};
use desperado::IqFormat;
use futures::StreamExt;
use rs162::sources::AisAsyncIqSource;
use tokio::io::{AsyncRead, AsyncWriteExt, BufWriter};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_vsock::{VsockAddr, VsockListener, VsockStream};

use crate::listener::VsockAxumListener;

/// Well-known context IDs from the AF_VSOCK address family.
const VMADDR_CID_HOST: u32 = 2;
const VMADDR_CID_ANY: u32 = 0xFFFF_FFFF;

const DEFAULT_IQ_PORT: u32 = 5000;
const DEFAULT_IQ_ADDR: &str = "sdr-ais-tap:5000";
const DEFAULT_HTTP_PORT: u32 = 8000;
const DEFAULT_LOG_PORT: u32 = 5001;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Vsock,
    Tcp,
}

fn param(env_key: &str, cmdline_key: &str) -> Option<String> {
    std::env::var(env_key)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| boot::kernel_param(cmdline_key))
}

fn main() {
    let transport = match std::env::var("SDR_TRANSPORT").as_deref() {
        Ok("tcp") => Transport::Tcp,
        _ => Transport::Vsock,
    };

    // PID 1 in the standalone Firecracker microVM has to mount /proc itself;
    // under Kata/Kubernetes /proc is already mounted by the container runtime.
    if transport == Transport::Vsock && !Path::new("/proc/cmdline").exists() {
        boot::mount_proc();
    }

    let allowed_origin = param("SDR_ORIGIN", "sdr.origin")
        .unwrap_or_else(|| "https://sdr-ais.cxcc.nl".to_string());
    let http_port = param("SDR_HTTP_PORT", "sdr.http_port")
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_HTTP_PORT);
    let excluded_mmsi: HashSet<u32> = param("SDR_EXCLUDE_MMSI", "sdr.exclude_mmsi")
        .map(|s| s.split(',').filter_map(|v| v.parse().ok()).collect())
        .unwrap_or_default();
    if !excluded_mmsi.is_empty() {
        eprintln!("guest: excluding {} MMSIs from live stream", excluded_mmsi.len());
    }

    let pipe_tx = boot::redirect_stdin_from_pipe().expect("failed to rewire stdin");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        // One worker for the DSP, one for the HTTP side. The VM is configured
        // with 2 vCPUs to match.
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    runtime.block_on(async move {
        let (state, _tx) = api::AppState::new(allowed_origin.clone());
        let (log_tx, _) = broadcast::channel::<String>(512);

        tokio::spawn(decode_loop(state.clone(), log_tx.clone(), excluded_mmsi));

        match transport {
            Transport::Vsock => {
                let iq_port = param("SDR_IQ_PORT", "sdr.iq_port")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(DEFAULT_IQ_PORT);
                let log_port = param("SDR_LOG_PORT", "sdr.log_port")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(DEFAULT_LOG_PORT);

                tokio::spawn(feed_iq_vsock(iq_port, pipe_tx));
                tokio::spawn(serve_position_log(log_port, log_tx));

                eprintln!("guest: serving API on vsock port {http_port}, origin {allowed_origin}");

                let listener = VsockAxumListener::bind(VMADDR_CID_ANY, http_port)
                    .expect("failed to bind vsock listener");

                if let Err(e) = axum::serve(listener, api::router(state)).await {
                    eprintln!("guest: server exited: {e}");
                }
            }
            Transport::Tcp => {
                let iq_addr = std::env::var("SDR_IQ_ADDR")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| DEFAULT_IQ_ADDR.to_string());
                let bind_port = u16::try_from(http_port).expect("SDR_HTTP_PORT out of u16 range");

                tokio::spawn(feed_iq_tcp(iq_addr, pipe_tx));

                eprintln!("guest: serving API on tcp 0.0.0.0:{bind_port}, origin {allowed_origin}");

                let listener = TcpListener::bind(("0.0.0.0", bind_port))
                    .await
                    .expect("failed to bind TCP listener");

                if let Err(e) = axum::serve(listener, api::router(state)).await {
                    eprintln!("guest: server exited: {e}");
                }
            }
        }
    });

    // Returning from PID 1 panics the kernel. If the server ever stops, exit
    // deliberately so Firecracker's `panic=1 reboot=k` restarts us cleanly.
    eprintln!("guest: server loop ended, requesting restart");
    std::process::exit(1);
}

/// Pull raw I/Q from the host over vsock and push it into the stdin pipe.
///
/// Reconnects forever: the host-side tap may be restarted independently (for
/// example when the dongle is replugged) and the VM should recover without
/// intervention.
async fn feed_iq_vsock(port: u32, pipe_fd: OwnedFd) {
    let mut pipe = match tokio::net::unix::pipe::Sender::from_owned_fd(pipe_fd) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("guest: cannot open I/Q pipe: {e}");
            return;
        }
    };

    loop {
        match VsockStream::connect(VsockAddr::new(VMADDR_CID_HOST, port)).await {
            Ok(mut stream) => {
                eprintln!("guest: I/Q feed connected to host vsock port {port}");
                copy_iq_stream(&mut stream, &mut pipe).await;
            }
            Err(e) => eprintln!("guest: I/Q connect failed: {e}"),
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Pull raw I/Q from the tap Service over TCP and push it into the stdin pipe.
async fn feed_iq_tcp(addr: String, pipe_fd: OwnedFd) {
    let mut pipe = match tokio::net::unix::pipe::Sender::from_owned_fd(pipe_fd) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("guest: cannot open I/Q pipe: {e}");
            return;
        }
    };

    loop {
        match TcpStream::connect(&addr).await {
            Ok(mut stream) => {
                let _ = stream.set_nodelay(true);
                eprintln!("guest: I/Q feed connected to tcp://{addr}");
                copy_iq_stream(&mut stream, &mut pipe).await;
            }
            Err(e) => eprintln!("guest: I/Q connect to {addr} failed: {e}"),
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Copy raw CU8 I/Q bytes into the stdin pipe, realigning if the stream ends
/// mid-sample.
async fn copy_iq_stream<R: AsyncRead + Unpin>(
    stream: &mut R,
    pipe: &mut tokio::net::unix::pipe::Sender,
) {
    let copied = tokio::io::copy(stream, pipe).await;

    // The stream is unframed interleaved CU8: two bytes per complex sample, I
    // then Q. If a connection dies mid-sample we have delivered an orphan I
    // byte, and every subsequent sample would be read with I and Q transposed —
    // which the demodulator does not report as an error, it just silently stops
    // decoding. Emit one padding byte to restore alignment.
    match copied {
        Ok(n) if n % 2 == 1 => {
            let _ = pipe.write_all(&[0x80]).await;
            eprintln!("guest: I/Q feed ended mid-sample, realigned");
        }
        Ok(_) => eprintln!("guest: I/Q feed closed by peer"),
        Err(e) => eprintln!("guest: I/Q feed error: {e}"),
    }
}

/// Demodulate and decode whatever arrives on stdin, publishing valid positions.
async fn decode_loop(
    state: api::AppState,
    log_tx: broadcast::Sender<String>,
    excluded_mmsi: HashSet<u32>,
) {
    let mut source = AisAsyncIqSource::from_stdin(AIS_SAMPLE_RATE, IqFormat::Cu8);
    let mut filter = OutlierFilter::new();

    while let Some(item) = source.next().await {
        let message = match item {
            Ok(m) => m,
            Err(e) => {
                eprintln!("guest: demod error: {e}");
                continue;
            }
        };

        let Some(decoded) = message.decode() else {
            continue;
        };

        let Some(pos) = extract_position(
            &decoded,
            message.timestamp,
            message.channel,
            message.signal_level,
        ) else {
            continue;
        };

        if let Ok(json) = serde_json::to_string(&pos) {
            let _ = log_tx.send(json);
        }

        if excluded_mmsi.contains(&pos.mmsi) {
            continue;
        }

        if filter.is_valid(&pos) {
            state.publish(pos);
        }
    }

    eprintln!("guest: decode loop ended");
}

/// Stream all decoded positions to a host-side logger over vsock.
async fn serve_position_log(port: u32, log_tx: broadcast::Sender<String>) {
    let listener = match VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("guest: failed to bind log port {port}: {e}");
            return;
        }
    };
    eprintln!("guest: position log stream on vsock port {port}");

    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let rx = log_tx.subscribe();
                tokio::spawn(stream_positions(stream, rx));
            }
            Err(e) => {
                eprintln!("guest: log accept error: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn stream_positions(stream: VsockStream, mut rx: broadcast::Receiver<String>) {
    let mut writer = BufWriter::new(stream);
    loop {
        match rx.recv().await {
            Ok(json) => {
                if writer.write_all(json.as_bytes()).await.is_err() {
                    break;
                }
                if writer.write_all(b"\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}
