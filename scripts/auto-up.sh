#!/usr/bin/env bash
#
# Boot-time bring-up, triggered by the sdr-ais systemd user unit (README,
# "Start on boot"). Starts the microVM and the Funnel only when the RTL-SDR
# is attached; with no dongle it withdraws the Funnel and leaves the whole
# stack down, so a box without its radio advertises nothing.

source "$(dirname "${BASH_SOURCE[0]}")/config.sh"

# At early boot the user manager can outrun udev, so the raw USB node may
# still have root:root permissions — the plugdev rule has not been applied
# yet. The guest's I/Q reconnect loop recovers on its own, but waiting a
# few seconds skips that noise in the common case.
sleep 5

if rtlsdr_present; then
    log "RTL-SDR present: bringing up the microVM and Funnel"
    "$REPO_ROOT/scripts/vm-up.sh" && "$REPO_ROOT/scripts/funnel-up.sh"
else
    log "no RTL-SDR attached: leaving everything down"
    "$REPO_ROOT/scripts/funnel-down.sh"
fi
