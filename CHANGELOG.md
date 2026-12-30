# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- **The dashboard server's cache thread is event-driven** — it used to
  wake every 250ms to poll the sampler and check whether anyone was
  still watching, so a parked, idle server still cost about 0.017%
  CPU. It now blocks on the sampler channel, waking when a sample
  lands or at the park deadline 10s after the last accepted request,
  and blocks indefinitely once parked; the next accepted request
  unparks the sampler directly. Requests rejected by the
  Host/Origin/method checks still cannot keep the sampler awake, a
  snapshot older than 10s is still refused with a 503, and a dead
  sampler is recorded and stops the thread instead of spinning it.
  The wakeup is expected to be eliminated, but idle cost has not yet
  been re-measured on hardware (see `docs/budget.md`).

- **Swap-growth pressure is judged by rate, not absolute growth** —
  `swap_growth` now requires at least 256 MB of growth at
  256 MB/min or faster, and `swap_growth_fast` 1024 MB/min or
  faster (the old absolute thresholds read at a one-minute
  baseline, so a verdict a minute after the previous question is
  unchanged). Growth spread over a long gap — 2 GB across the
  15-minute baseline window, say — no longer reads as thrashing,
  and a large but stable swap stock was and remains no reason at
  all. The reason detail now carries the rate:
  `swap grew 412 MB in the last 63s (392 MB/min)`. Reason codes,
  severities and the summary sentence are unchanged.
- **`--interval` is clamped at the top as well as the bottom** —
  `snapshot`/`pressure` windows clamp to 20–60000 ms and
  `watch -i` to 1–3600 s, instead of accepting values that block
  for days. Clamping (not rejecting) matches the existing floor,
  and `sample_ms` reports the window actually measured.

- **CI and release builds now run on Node 26** — the dashboard is built
  with the current Active LTS (Node 22 is in Maintenance and reaches
  end-of-life in April 2027), and `@types/node` moves to 26 with it so
  the types the dashboard compiles against describe the runtime that
  builds it. Nothing in the shipped app changes: Node is a build-time
  tool here, and building from source still works on Node 22 or newer.

### Fixed

- **Non-finite readings can no longer serialize as `null`** — JSON
  has no NaN or infinity, and serde_json silently emitted them as
  `null`, breaking the never-null schema for any consumer typed
  against `number`. A NaN/±inf reading now reads as `0` everywhere
  (the value an absent temperature already used), enforced both
  when a snapshot is built and in the serializer itself, so no
  construction path can put a `null` on the wire.
- **Concurrent `vitals pressure` runs no longer share a history
  temp file** — the trend baseline was written through one fixed
  `last.json.tmp`, so simultaneous writers interleaved into the
  same file and could publish each other's half-written bytes or
  fail when the other rename took the file away. Each writer now
  uses a unique sibling temp name (pid, sequence, timestamp,
  opened `create_new`) and still publishes by atomic rename, so
  the last writer to finish wins whole.
### Security

- **A withdrawn update is no longer installed from the parked offer** —
  the installer now re-reads `releases/latest` before downloading and
  again before swapping the staged bundle into place, and installs only
  if the release is still the latest one offered, at the same version
  and asset URLs the check saw. A release yanked, superseded, turned
  back into a draft, or stripped of its assets between the check and
  the install — including one parked behind an in-flight check — is
  refused, its staging directory removed, and the stale menu offer
  dropped in favour of a fresh check. If `latest` cannot be re-read,
  the install fails closed instead of trusting the parked copy.
- ***View Release* only opens pages inside this repository** — the
  release page URL comes from the network's `html_url`, so it now gets
  the same prefix discipline as the asset URLs: only
  `https://github.com/billsun9305/vitals/…` is accepted, anything else
  (another host, a sibling repository, a non-https scheme, dot segments
  that normalise out of the repository) is replaced with the canonical
  release page when the release is read, and re-checked at the point of
  opening before anything is handed to the browser.

## [0.2.1] - 2026-12-30

### Added

- **App icon** — `Vitals.app` now carries its own icon (a chip with an
  ECG trace across it) instead of the generic macOS placeholder, so it is
  recognisable in Finder, Launchpad and the Dock tile the dashboard
  window opens. The menu bar item is unchanged.

### Security

- **The updater now requires the update to be Vitals, not just
  same-team** — the designated requirement a staged bundle must
  satisfy gains an `identifier "com.billsun.vitals"` clause alongside
  the Developer ID chain and Team ID checks. Before, any other app
  signed by the same team would have passed and replaced Vitals; the
  identifier is part of the signed code directory, so it cannot be
  edited after signing. Ad-hoc copies still skip the signature check,
  as before.
- **The updater refuses hostile archive paths explicitly** — unpacking
  no longer relies on the tar crate's defaults alone: absolute paths,
  `..` traversal, entries outside `Vitals.app`, device/fifo/sparse
  entries, symlink and hardlink targets that escape the bundle, and
  entries written through a symlink the archive itself plants are all
  refused in the listing pass, before anything is written. A
  legitimate bundle symlink (framework `Versions/Current -> A`) still
  unpacks. Single entries are also capped at 256 MiB, alongside the
  existing total-size and entry-count ceilings.

### Changed

- **Building from source now needs Rust 1.95** — the workspace
  `rust-version` floor rises from 1.82 to 1.95. The old floor was already
  untrue: macmon 0.13 needs Rust 1.85 and sysinfo 0.40 needs 1.95, so no
  1.82 toolchain could build the current dependency set. The released
  binary is unaffected. Raising the floor also unblocks the sha2 0.11 and
  libproc 0.15 upgrades that Dependabot was told to ignore.

## [0.2.0] - 2026-12-29

### Added

- **Menu bar icon display modes** — *Menu Bar Display* in the tray dropdown
  switches the status item between the original text readout (the default),
  an icon-only ECG trace, and the trace plus the CPU percentage, for
  crowded or notched menu bars. The icon encodes state in colour and shape
  (normal, warning, critical, still sampling, sampler failed) from the
  panel's 70%/90% thresholds, the kernel memory-pressure and thermal
  signals, and a three-sample CPU debounce; the full numbers move to the
  tooltip and accessibility value, and the update dot to the icon's corner.
  The choice persists in `NSUserDefaults` (`menuBarDisplayMode`).

### Changed

- **Total power now includes memory** — the macmon 0.13 upgrade replaced
  the old all-power figure with chip power, which counts memory alongside
  CPU, GPU and ANE, so the Power readout (and `power_total_w` in JSON)
  reads higher than in 0.1.0 on the same workload. Nothing is wrong with
  the machine; the number covers more of it. Dependency updates otherwise
  (sysinfo 0.40, objc2 0.6.5, TypeScript 7, and the usual patch bumps)
  change no behaviour.

### Security

- **`vitals serve` refuses to be triggered by other sites** — a request
  carrying a non-loopback `Origin` is now refused with 403 and only `GET`
  is served (405 otherwise), so a page on any website can no longer make
  the server repeatedly enumerate the process table via a `no-cors` fetch
  it cannot even read. `/api/top` and `/api/pressure` answers are also
  cached for 2 seconds, capping how often that work can be triggered at
  all. The dashboard (same-origin) and local tools like curl (no `Origin`)
  are unaffected.
- **The updater refuses oversized downloads and archives** — `SHA256SUMS`
  is capped at 1 MiB and the tarball at 100 MiB, enforced while the body
  streams (the transfer is cancelled the moment it crosses the limit, and
  the partial file is removed), and unpacking is capped at 500 MiB total
  across at most 10,000 entries, checked from the archive listing before
  anything is written. The real artifact is ~1.8 MB, so these are bounds
  against a hostile or broken server, not sizes anyone should meet.

### Fixed

- **A failing sampler no longer serves old data as live** — sampler
  errors were swallowed and the cached snapshot served forever with a
  fresh-looking 200. The server now tracks the last successful sample;
  past 10 seconds without one, `/api/snapshot` and `/api/pressure`
  answer 503 naming the age and the sampler's last error. The dashboard
  shows that message, marks the last good sample as not live, and offers
  a Retry button alongside its automatic per-second retry.

## [0.1.0] - 2026-09-10

The first release. Everything below is new.

### Added

- **CLI** — `vitals snapshot`, `top`, `pressure` and `watch`: CPU, GPU,
  memory, swap, power, temperature, thermal state and per-core detail for
  Apple Silicon, sampled in-process from IOReport with no `sudo` and no
  subprocess, as versioned JSON (`schema_version`) with `--human` variants.
- **`vitals pressure`** — a semantic verdict (`nominal` / `warning` /
  `critical`) with reasons, the likely process, a one-sentence summary and
  an optional exit code, built to be quoted by an agent rather than parsed.
- **Menu bar app** — the same binary with no arguments is an `NSStatusItem`
  with live text and a custom-drawn dropdown panel (CPU with per-core bars,
  GPU, memory judged by the kernel's pressure signal, power). Nothing
  redraws while the dropdown is closed; sampling backs off while the
  display sleeps. `make install-app` installs it to `/Applications`.
- **Localhost server and dashboard** — `vitals serve` exposes
  `/api/snapshot`, `/api/top`, `/api/pressure` and `/api/version` on
  `127.0.0.1` only,
  with a strict `Host` check, and serves an embedded React dashboard:
  verdict card, stat tiles with trends, a 2/5/15-minute range, CPU and GPU
  charts with crosshair and tooltip, per-core bars, memory and swap meters,
  a ranked process table, a table view for every chart, and light/dark
  themes. Polling stops whenever the page is hidden.
- **Native dashboard window** — *Open Dashboard* in the tray (or a Finder
  double-click on the running app) opens the dashboard in a `WKWebView`
  window with a Dock tile and app menu that exist only while it is open.
- **`docs/agents.md`** — the JSON contract written for agents, and
  **`docs/budget.md`** — every performance promise with its measurement.
- **Releases** — `scripts/release.sh` cuts a version; the tag builds,
  signs, notarizes and publishes `Vitals-<version>.dmg`, the updater's
  tarball and `SHA256SUMS` on GitHub Releases.
- **In-app updates** — the menu bar app checks GitHub Releases daily and
  on demand, shows an accent dot and an *Update to Vitals x.y.z…* row, and
  installs with one click after verifying the hash and, for a signed copy,
  the Developer ID signature.
- **Start at Login** — the app registers itself with `SMAppService` on its
  first launch, with a toggle in the menu. There is no LaunchAgent.

[Unreleased]: https://github.com/billsun9305/vitals/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/billsun9305/vitals/releases/tag/v0.1.0
