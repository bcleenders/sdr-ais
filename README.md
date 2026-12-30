# sdr-ais

**Live map:** <https://sdr-ais.cxcc.nl/>

Receives [AIS](https://en.wikipedia.org/wiki/Automatic_identification_system) vessel position broadcasts on 161.975 / 162.025 MHz with an RTL-SDR and serves them as a live JSON feed.

There are two ways to run it.

**Local** — `sdr-ais` binds the dongle directly and serves a Leaflet map on `localhost:3000`.
This is the development workflow; no sandbox, no vsock.

**Public** — the decoder and the web server run inside a Firecracker microVM with no network device, fed raw radio samples from the host over vsock, and published to the internet through Tailscale Funnel.
That is what the rest of this document is about.

## Why a microVM

Two components handle untrusted input: the **web server** (HTTP from the open internet) and the **AIS decoder** (radio frames from any VHF transmitter in range).
Both run inside the microVM rather than decoding on the host and forwarding JSON, so the DSP chain and protocol parser stay sandboxed.
The host only keeps the USB dongle, an opaque TCP-to-vsock proxy, and a bounded position logger.

## How it fits together

```
                                     ┌─────────── Firecracker microVM ───────────┐
                                     │  no network device · read-only rootfs     │
   RTL-SDR                           │  no shell · no libc · one static binary   │
      │ USB                          │                                           │
      ▼                              │            ┌──────────────┐               │
 ┌──────────┐   raw CU8 I/Q          │   pipe     │ rs162 demod  │               │
 │   tap    │───────────────────────▶│──▶ fd 0 ──▶│ AIS decode   │               │
 └──────────┘   vsock host:5000      │            │ vessel table │               │
                                     │            └──────┬───────┘               │
 ┌──────────┐                        │                   ▼                       │
 │  proxy   │◀───────────────────────│───────────  axum HTTP/WS                  │
 └────┬─────┘   vsock guest:8000     │             (AF_VSOCK :8000)              │
      │                              └───────────────────────────────────────────┘
      │ 127.0.0.1:8080
      ▼
 ┌──────────────────┐
 │ tailscale funnel │  terminates TLS, forwards plaintext to loopback
 └────────┬─────────┘
          │ :443
          ▼
     the internet
```

Four host processes, all unprivileged:

| Process | Job | Reads from the guest? |
|---|---|---|
| `sdr-ais-host tap` | Configures the dongle, copies raw samples to the guest | **No** — write-only |
| `firecracker` | Runs the microVM | n/a |
| `sdr-ais-host proxy` | Bridges loopback TCP to the guest's vsock listener | Yes, as opaque bytes |
| `sdr-ais-host log` | Records decoded positions to SQLite | Yes, bounded NDJSON (`serde_json`) |

Neither `tap` nor `proxy` contains a parser; `log` is the only host process that parses guest output, and it caps each line at 4 KiB before deserializing.

## How the vsock plumbing actually works

A Firecracker guest has no USB and no NIC. Its only channel to the host is a virtio-vsock device, which Firecracker exposes on the host side as a **Unix domain socket** — not as a host `AF_VSOCK` socket, which is the part that usually trips people up. `socat` cannot talk to it directly, because each direction has its own small convention.

**Host → guest** (used by the HTTP proxy). Connect to the base socket, then announce which guest port you want:

```
connect  /run/user/1000/sdr-ais/vsock.sock
send     "CONNECT 8000\n"
recv     "OK 1234\n"          ← guest had a listener; raw bytes follow
                              ← immediate EOF means it did not
```

**Guest → host** (used by the I/Q feed). The guest connects to CID 2 (`VMADDR_CID_HOST`) on port 5000. Firecracker responds by connecting to a Unix socket whose path is the base path with the port appended:

```
/run/user/1000/sdr-ais/vsock.sock_5000
```

so the tap simply listens there. There is no handshake in this direction — that is why the I/Q feed uses it, and why the tap can be write-only.

Inside the guest, `AIS_SAMPLE_RATE` is 288 kHz complex-u8, so the feed runs at 576 KB/s. Firecracker's vsock handles far more than that.

### Two details worth knowing

**Why the guest rewires its own stdin.** `rs162` can only take I/Q from a file, a TCP socket, or stdin — there is no constructor that accepts an arbitrary reader, and the guest has no network stack to offer it a TCP socket. Since the guest binary is PID 1, it creates a pipe and `dup2`s the read end onto its own fd 0, then feeds that pipe from vsock. `AisAsyncIqSource::from_stdin` is then satisfied, and the VM still contains no network stack at all.

**Why reconnects pad a byte.** The I/Q stream is unframed interleaved CU8: two bytes per sample, I then Q. If the tap restarts mid-sample, the guest has received an orphan I byte, and every subsequent sample would be read with I and Q transposed. The demodulator does not report this as an error — it just silently stops decoding, forever. So the guest counts bytes per connection and writes one padding byte when a connection ends on an odd count.

## The guest filesystem

```
/init    the static binary (1.4 MB), PID 1
/proc    mounted at boot, to read the kernel command line
/dev     empty
```

That is the entire userland. There is no shell, no `busybox`, no dynamic loader, and the root filesystem is mounted read-only. Firecracker is started with `--no-api`, so there is no control-plane socket to reconfigure the VM once it is running.

Runtime configuration arrives on the kernel command line (`sdr.origin`, `sdr.iq_port`, `sdr.http_port`, `sdr.log_port`, `sdr.exclude_mmsi`), so changing the allowed origin needs a VM restart rather than a rebuild.

## Setup

### 1. Host preparation (once, needs root)

```bash
sudo ./scripts/setup-host.sh
```

The RTL-SDR Blog V3 is electrically a DVB-T television receiver and reports USB ID `0bda:2838`, so Linux binds `dvb_usb_rtl28xxu` to it on plug-in. A USB interface can only have one driver, so userspace cannot claim the device until that one lets go. The script blacklists the DVB modules, installs a udev rule giving the `plugdev` group access to the raw USB node, and enables systemd lingering so the VM survives you logging out.

If the dongle was already plugged in, replug it afterwards.

### 2. Build

```bash
./scripts/build.sh
```

Builds the host binaries, builds the guest statically against musl, and assembles the root filesystem with `mke2fs -d` — which populates an image from a directory without mounting it, so no root is needed.

The guest kernel is any uncompressed Firecracker `vmlinux` with `CONFIG_VIRTIO_VSOCKETS` and `CONFIG_EXT4_FS`. If `vm/vmlinux` is missing the script will reuse one from `~/src/firecracker-getting-started/`, or tell you where to fetch one.

### 3. Run

```bash
./scripts/vm-up.sh      # start tap, microVM, proxy and logger
./scripts/vm-down.sh    # stop all four, clean up sockets
```

`vm-up.sh` waits for the guest to answer `/healthz` and prints the logs if it does not. Logs live in `/run/user/$UID/sdr-ais/`.

### 4. Publish

```bash
./scripts/funnel-up.sh    # expose to the internet
./scripts/funnel-down.sh  # withdraw
```

Kept separate from `vm-up.sh` because going public should be a deliberate act.

### 5. Start on boot (optional)

Everything here runs unprivileged, so the boot trigger is a systemd **user** unit — linger (enabled by `setup-host.sh`) starts the user manager at boot without a login session.
`scripts/auto-up.sh` then starts the microVM and brings up the Funnel, but only when the dongle is attached; with no RTL-SDR it withdraws the Funnel and leaves the stack down.

To install the unit for your user, run from the repo root:

```bash
mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/sdr-ais.service <<EOF
[Unit]
Description=sdr-ais boot bring-up (stack + Funnel, only with the dongle)

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=$PWD/scripts/auto-up.sh

[Install]
WantedBy=default.target
EOF
systemctl --user daemon-reload
systemctl --user enable sdr-ais.service
```

The unit is only the trigger: `vm-up.sh` / `vm-down.sh` still manage the four processes by PID file, so manual control works exactly as before.
After a reboot, `systemctl --user status sdr-ais` shows whether the stack came up, and `journalctl --user -u sdr-ais` has the boot log.

## Public exposure (Tailscale Funnel)

The frontend connects to `wss://azha.tail36e7a.ts.net/ws`.
Funnel only serves `*.ts.net` names (on ports 443, 8443, or 10000) with a Tailscale-provisioned Let's Encrypt certificate, so a custom-domain `CNAME` fails TLS verification.
If a custom domain or rate limiting is needed later, proxy through Cloudflare with SSL mode *Full*.

### Prerequisites

Enable two settings in the Tailscale admin console before running `funnel-up.sh`:

- **DNS**: MagicDNS and HTTPS Certificates on.
- **Access controls**: grant the `funnel` attribute to this node (target must be a tailnet IP, user, group, tag, or `*` — not a MagicDNS name):

  ```json
  "nodeAttrs": [
    { "target": ["<node-tailnet-ip>"], "attr": ["funnel"] }
  ]
  ```

## API

Read-only: no writes, path parameters, query parameters, or request bodies.
Funnel mounts only `/ws`; every other path 404s at Tailscale and never reaches the microVM.

| Endpoint | Public | Returns |
|---|---|---|
| `GET /ws` | **yes** | WebSocket; replays the current vessel table on connect, then streams decoded positions |
| `GET /v1/vessels` | no (loopback only) | JSON array, most recent position per vessel |
| `GET /metrics` | no | Prometheus exposition: tracked-vessel counts by activity (moored/moving/other) and per-vessel speed, capped at the 512 most recently heard vessels |
| `GET /healthz` | no (loopback only) | `ok` |

```bash
# public
websocat wss://azha.tail36e7a.ts.net/ws

# loopback only, on the host
curl -s http://127.0.0.1:8080/v1/vessels | jq length
```

A plain `GET /ws` without WebSocket upgrade headers returns 400.

## Security notes

**Contained.** A bug in the HTTP layer or the AIS decoder gets an attacker a process inside a VM with no network device, a read-only disk, no shell to exec, a write-only I/Q tap, an opaque HTTP proxy, and a position logger that only accepts bounded 4 KiB NDJSON lines into SQLite.
Escaping requires a Firecracker/KVM vulnerability or a bug in `serde_json`/SQLite via `sdr-ais-host log`.

**Bounded.** The vessel table evicts least-recently-heard entries past 4096.
Streaming clients are capped at 64, proxy connections at 128, request bodies at 0 bytes, and responses at a 30-second timeout.
`/metrics` exports at most 512 per-vessel speed series per scrape, so a table full of stale or hostile MMSIs cannot explode the scraper's cardinality.

**Origin checking is not authentication.** `/v1/vessels` sets CORS and `/ws` checks `Origin` manually to stop other websites from embedding the feed in a user's browser.
Requests without an `Origin` header are allowed so `websocat`/`curl` work; this is public vessel data.

**Not covered.** Funnel publishes the node's MagicDNS name (and Let's Encrypt logs it to Certificate Transparency) with no rate limiting in front of the proxy.
