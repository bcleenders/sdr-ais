//! Host-side plumbing for the sandboxed AIS API.
//!
//! Three jobs, run as separate processes so privileges stay isolated:
//!
//!   `tap`   — owns the RTL-SDR. Copies raw CU8 I/Q into the guest.
//!             Write-only: it never reads a byte the guest sends.
//!   `proxy` — owns no hardware. Bridges loopback TCP (which Tailscale Funnel
//!             serves) to the guest's vsock HTTP listener as opaque bytes.
//!   `log`   — owns no hardware. Reads bounded NDJSON position lines from the
//!             guest over vsock and stores them in SQLite.
//!
//! All radio demodulation, AIS decoding, and HTTP parsing happen inside the
//! microVM.

mod log;
mod proxy;
mod tap;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "sdr-ais-host", about = "Host-side bridge for the sandboxed AIS API")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Stream raw I/Q from the RTL-SDR into the guest over vsock or TCP.
    Tap {
        /// Firecracker vsock UDS path, without the port suffix. The guest dials
        /// out to host port `--port`, so Firecracker connects to
        /// `<uds-path>_<port>`, which is what this command listens on.
        #[arg(long, conflicts_with = "tcp_listen", required_unless_present = "tcp_listen")]
        uds_path: Option<String>,

        /// TCP address to listen on for in-cluster (Kubernetes) mode, e.g. `0.0.0.0:5000`.
        #[arg(long, conflicts_with = "uds_path", required_unless_present = "uds_path")]
        tcp_listen: Option<String>,

        /// Host vsock port the guest dials out to (used with `--uds-path`).
        #[arg(long, default_value_t = 5000)]
        port: u32,

        /// RTL-SDR device index.
        #[arg(long, default_value_t = 0)]
        device: usize,

        /// Manual gain in dB. Defaults to 49.6, the maximum useful for AIS.
        #[arg(long)]
        gain: Option<f64>,

        /// Enable bias-tee power for an active antenna.
        #[arg(long)]
        bias_tee: bool,

        /// Exit non-zero if opening or streaming from the USB dongle fails.
        /// Useful in Kubernetes so kubelet restarts the pod and re-allocates
        /// the device node after a USB replug.
        #[arg(long)]
        exit_on_usb_error: bool,
    },

    /// Log all decoded positions from the guest to a SQLite database.
    Log {
        /// Firecracker vsock UDS path (the base path, no port suffix).
        #[arg(long)]
        uds_path: String,

        /// Guest vsock port the position log stream listens on.
        #[arg(long, default_value_t = 5001)]
        guest_port: u32,

        /// Path to the SQLite database file.
        #[arg(long, default_value = "positions.db")]
        db: String,
    },

    /// Bridge loopback TCP to the guest's vsock HTTP listener.
    Proxy {
        /// Firecracker vsock UDS path (the base path, no port suffix).
        #[arg(long)]
        uds_path: String,

        /// Guest vsock port the API listens on.
        #[arg(long, default_value_t = 8000)]
        guest_port: u32,

        /// Loopback address to listen on. Must stay on localhost: Tailscale
        /// Funnel connects from the same host, and binding wider would expose
        /// the API on the LAN without TLS.
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: String,
    },
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    match args.command {
        Command::Log {
            uds_path,
            guest_port,
            db,
        } => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(log::run(&uds_path, guest_port, &db))
        }

        Command::Tap {
            uds_path,
            tcp_listen,
            port,
            device,
            gain,
            bias_tee,
            exit_on_usb_error,
        } => {
            let target = match (uds_path, tcp_listen) {
                (Some(uds_path), None) => tap::ListenTarget::VsockUds { uds_path, port },
                (None, Some(addr)) => tap::ListenTarget::Tcp(addr),
                _ => unreachable!("clap enforces exactly one of --uds-path or --tcp-listen"),
            };
            tap::run(target, device, gain, bias_tee, exit_on_usb_error)
        }

        Command::Proxy {
            uds_path,
            guest_port,
            listen,
        } => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(proxy::run(&uds_path, guest_port, &listen))
        }
    }
}
