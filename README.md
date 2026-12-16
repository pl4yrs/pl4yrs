# Pl4yrs workspace

[![Coverage Status](https://coveralls.io/repos/github/pl4yrs/pl4yrs/badge.svg?branch=test/improve-test-coverage)](https://coveralls.io/github/pl4yrs/pl4yrs?branch=test/improve-test-coverage)

This is the monorepo containing the different components for the Pl4yrs stack:

* `pl4yrs-backend` - The backend API for controlling the device configuration and status.
* `pl4yrsd` - The media playing daemon.
* `pl4yrs-tui` - The TUI application to control pl4yrs.
* `pl4yrs-api` - The public API crate to be shared across backend and clients.

## Debian packages

`pl4yrs-backend` and `pl4yrs-tui` are packaged as `.deb`s for Debian trixie arm64
via [cargo-deb](https://github.com/kornelski/cargo-deb).

```bash
scripts/build-deb.sh               # builds both packages
scripts/build-deb.sh --debrev 1    # override tagged-release revision (default is 1+<utc commit date>.g<sha>)
```

On macOS the script builds the `pl4yrs-deb-builder` image (`packaging/Dockerfile`,
rust:1-trixie + cargo-deb) once and re-executes itself inside it. Output lands in `dist/`.

Install on a device:

```bash
apt install ./pl4yrs-backend_*.deb ./pl4yrs-tui_*.deb
```

## System administration API

The backend exposes system settings and update orchestration under `/system/*`
in addition to the playback routes. **The API is currently unauthenticated and
intended for trusted LANs only**: any client that can reach the backend port
can control playback, change update settings, install updates, reboot the
device and toggle SSH.

Authentication will be added in the near future. For now, make sure you run Pl4yrs
on trusted networks.

### Settings

`GET /system/settings` returns the effective update settings; `PATCH` changes
them:

```json
{"update": {"channel": "stable", "mode": "manual", "idle_reboot_minutes": 30}}
```

- `channel`: `stable` or `prerelease`. Which GitHub releases are eligible.
  Switching channels never changes the installed image flavor (dev/production)
  or boot family, and never downgrades. Changes will become effective from the
  next upgrade onward.
- `mode`: `manual` (default) or `automatic`, see below.
- `idle_reboot_minutes`: continuous idle time required before an automatic
  reboot (default 30).

Runtime preferences persist in `/etc/pl4yrs/backend.d/runtime.toml` and survive
reboots and OS updates.

Precedence is CLI/env override > runtime preferences > image `backend.toml` defaults
> built-in defaults. The response reports the `channel_source`.
Settings pinned by CLI/env (`override`) cannot be changed through the API and are rejected
explicitly. A malformed runtime file falls back to safe manual defaults with
`config_error` set rather than being overwritten.

### Updates

The device discovers signed OS bundles from the GitHub releases of the
configured repository, matching the exact image name of the running system.

- `POST /system/updates/check`: refresh discovery in the background.
- `GET /system/updates`: candidate, operation state, capabilities and idle
  countdown. `GET /system/updates/events` streams the same as SSE.
- `POST /system/updates/install`: `{"candidate_id": "...", "confirm": true}`
  stages the update into the inactive boot slot. Bundle signatures are always
  verified by the Rugix daemon. The install itself does not reboot.
- `POST /system/reboot`: `{"confirm": true}` reboots into the staged slot.

In **manual** mode nothing happens without an explicit request. If the player
is playing, buffering or unreachable, install/reboot are rejected unless the
request sets `"force": true`.

For a non-forced install, the consent to reboot is bound to uninterrupted
idle: if playback starts at any point before the reboot, the update stays
pending and requires an explicit reboot confirmation.

In **automatic** mode a compatible newer release is staged immediately when
found, even during playback, but the reboot only happens after
`idle_reboot_minutes` of continuous *fresh* idle player status (`Idle`,
`Paused` or `Stopped`). `Playing`, `Buffering`, unknown, unreachable or stale
status resets the timer.

After rebooting, the existing health gate (`pl4yrs-mark-good`) commits the new
slot or falls back to the previous one. The backend reports the outcome as
`completed`, `verifying_boot` or `rolled_back`. Operations that end in
`recovery_required` mean the outcome is ambiguous (e.g. worker crash or power
loss mid-install): inspect the device manually before retrying.

### SSH

`GET /system/ssh` reports the configured state and the actual service state
separately. `PUT /system/ssh` with `{"enabled": true}` enables sshd, but only
if a usable provisioned root key already exists.
There is no key management or password provisioning through the API.
Disabling requires `{"enabled": false, "confirm_disable": true}` because it
can terminate the very session you are using; keys are retained for later
re-enabling.
