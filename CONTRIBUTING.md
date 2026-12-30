# Contributing to vitals

Thanks for looking. vitals is small enough that one person can hold the
whole thing in their head, and the rules below exist to keep it that way.

## What you need

- An Apple Silicon Mac on macOS 14 or newer. There is no Intel build and no
  Linux build: the sampler reads Apple's IOReport, which only exists here.
- Rust, via `rustup`. `rust-toolchain.toml` selects the current stable
  toolchain with the `aarch64-apple-darwin` target, and rustup installs it
  the first time you run `cargo`. The minimum supported version is
  Rust 1.95, the `rust-version` in `Cargo.toml`.
- Node 22 or newer, for the dashboard in `dashboard/`.

No `sudo` and no entitlements. A local build is ad-hoc signed;
`SIGN_IDENTITY="Developer ID Application: …" make bundle` signs with an
identity of your own, which is how the release workflow builds — see
*Signing, updates and the hidden verbs* below.

## The loop

```bash
make build   # cargo build --release
make test    # cargo test --workspace
make lint    # cargo clippy --workspace --all-targets --examples -- -D warnings
make fmt     # cargo fmt --all
```

`make lint` must be clean, not merely free of hard errors: CI runs clippy
with `-D warnings`.

CI runs on GitHub's `macos-15` runners, which are virtual machines: Apple
Silicon underneath, but with no IOReport CPU channels, so the sampler cannot
be built there. Tests that need a real sample begin with
`vitals_core::skip_without_hardware!()` and return early on the runner
instead of failing, each printing a `skipped:` line that CI keeps in its
log by running the tests with `--nocapture` (the harness hides output from
passing tests otherwise). So CI proves the pure half of the suite and the build;
the sampling half only runs on a real Mac. Run `make test` locally before
merging anything that touches the sampler, the CLI verbs or the server.

The dashboard is embedded into the binary at build time:

```bash
cd dashboard
npm ci
npm run lint     # oxlint
npm run test     # vitest: API error contract and component tests
npm run build    # writes dashboard/dist, which `cargo build` picks up
```

so after changing anything under `dashboard/src`, run `npm run build`
*and then* `cargo build` — the binary does not notice the page changed on
its own. For iterating on the page, `npm run dev` serves the source with
hot reload and proxies `/api/*` to whatever `vitals serve` is on port 9876
(the menu bar app's own server counts).

`make test` is the Rust suite only; it does not run the dashboard's
vitest suite, so a dashboard change needs `npm run test` in `dashboard/`
as well (CI runs both). Two further Rust tests guard the idle budget
directly — the park cost and the sampler cadence — and are `#[ignore]`d
because each spends ~16s of wall clock doing nothing on purpose.
`make test-perf` runs them; do that before changing anything in
`cadence.rs` or the sampler worker, and put the numbers in the PR (see
rule 1 below).

To look at the menu bar dropdown without opening a menu — both themes, the
empty state, the error state — `cargo run --release --example render_panel
-- /tmp/panel` paints the same `drawRect:` to PNG files.

## Where things live

| Path | What it is |
|---|---|
| `crates/core` | Sampling, the JSON schema, the pressure verdict, process ranking. Pure Rust, no AppKit, heavily unit-tested. |
| `crates/app` | The `vitals` binary: CLI verbs, the localhost server, the menu bar tray and its window. |
| `dashboard/` | The Vite + React page the server embeds. |
| `docs/agents.md` | The JSON contract as an agent reads it. Update it whenever output changes. |
| `docs/budget.md` | Every performance number this project has promised, with how it was measured. |
| `resources/` | `Info.plist` for the bundle, plus `AppIcon.icns` and the `icon.png` master it is generated from. |
| `scripts/` | `bundle.sh` (what `make bundle` runs); `release.sh` and `changelog-section.sh` (cutting a release, see README); `release-secrets.sh` (the maintainer's one-time setup of the signing secrets); `make-icon.py` (regenerates the app icon from the source art). |

## Signing, updates and the hidden verbs

`make bundle` signs `dist/Vitals.app` ad hoc unless `SIGN_IDENTITY`
names a codesign identity, in which case it signs with the hardened
runtime and a timestamp — what `.github/workflows/release.yml` does
with the repository's Developer ID certificate. An ad-hoc build runs
and updates itself; only a Developer-ID-signed build verifies a
release's signature before installing it.

Three subcommands are hidden from `--help` because nothing but the app
itself should run them: `vitals window --url … --parent …` (the
dashboard window process), `vitals relaunch --parent … --app …` (the
updater's helper: waits for the tray to exit, then opens the new
bundle) and `vitals login-item on|off|status` (used by `make
uninstall-app` and the test below). The bare tray invocation also
takes a hidden `--update-source http://127.0.0.1:<port>/`, which
points the updater at a local server instead of GitHub and refuses
anything that is not loopback.

The updater and the login item are verified by running them. Before
tagging a release that changes either:

1. **Update, end to end.** Build the current version and bundle it;
   then bump `Cargo.toml` and `resources/Info.plist` to the next patch
   version, bundle again, and serve that bundle as a release:

   ```bash
   make bundle && cp -R dist/Vitals.app /tmp/old.app
   /usr/libexec/PlistBuddy -c 'Set :CFBundleShortVersionString 0.1.1' resources/Info.plist
   sed -i '' 's/^version = "0.1.0"/version = "0.1.1"/' Cargo.toml
   make bundle
   mkdir -p /tmp/serve/releases && cd /tmp/serve
   COPYFILE_DISABLE=1 tar --no-xattrs --no-mac-metadata -C "$OLDPWD/dist" -czf Vitals-0.1.1-arm64.tar.gz Vitals.app
   shasum -a 256 Vitals-0.1.1-arm64.tar.gz > SHA256SUMS
   cat > releases/latest <<'JSON'
   {"tag_name":"v0.1.1","draft":false,"prerelease":false,"html_url":"http://127.0.0.1:8000/","body":"Test release.",
    "assets":[{"name":"Vitals-0.1.1-arm64.tar.gz","browser_download_url":"http://127.0.0.1:8000/Vitals-0.1.1-arm64.tar.gz"},
              {"name":"SHA256SUMS","browser_download_url":"http://127.0.0.1:8000/SHA256SUMS"}]}
   JSON
   python3 -m http.server 8000 &
   cd "$OLDPWD" && git checkout -- Cargo.toml Cargo.lock resources/Info.plist
   ```

   Install `/tmp/old.app` as `/Applications/Vitals.app`, quit any
   running tray, and start it with
   `/Applications/Vitals.app/Contents/MacOS/vitals --update-source http://127.0.0.1:8000/`.
   Within a minute the dot appears; the dropdown's top row offers
   0.1.1; *Install and Relaunch* replaces the bundle and the new tray
   reports 0.1.1 as the latest. With both bundles signed by the same
   Developer ID the signature check passes; repeat with the 0.1.1
   bundle signed ad hoc and the install must refuse with a signature
   error, leaving 0.1.0 in place. Record the tray's footprint before
   and after a check in `docs/budget.md`.
2. **Login item.** After `make install-app`, Vitals is listed under
   System Settings → General → Login Items, the dropdown's *Start at
   Login* is checked, unchecking it removes the entry, and
   `/Applications/Vitals.app/Contents/MacOS/vitals login-item status`
   agrees with each state.
3. **Download.** After a tagged release, download the DMG with a
   browser, drag, open: no Gatekeeper dialog.
4. **Asset URLs.** After the release exists,
   `curl -sIL -H 'User-Agent: vitals/<version>' <each asset URL>` must end
   in `HTTP/2 200` with a plausible `Content-Length`. The download URL
   redirects to `objects.githubusercontent.com`, which is outside
   `download_base` by design; the hash and the signature cover the bytes,
   not the host.

## The rules that are not style

1. **The budget is a contract.** Idle CPU under 0.3%, memory under 25 MB,
   binary under 6 MB — see `docs/budget.md` for the current numbers and the
   method. A change to `crates/app/src/tray`, `crates/app/src/serve` or
   the sampler cadence must come with a measurement in the PR, taken the
   same way the doc describes, and the doc updated if a number moved.
2. **Nothing runs while nobody is looking.** The dropdown redraws only
   while open; the dashboard polls only while visible; the server starts on
   demand. A feature that needs a timer, a socket or a thread to exist
   while idle needs a very good reason.
3. **No `sudo`, no subprocesses, no `powermetrics`.** Everything is read
   in-process. The one subprocess in the codebase is the updater's
   `vitals relaunch` helper — our own binary, started so the new bundle
   can be opened after the tray exits — and the dashboard window, which
   is a second process by design (`docs/budget.md`).
4. **Pure decisions get unit tests; AppKit does not get unit tests.**
   Extract the arithmetic or the rule into a function and test that (see
   `tray/panel.rs` and `tray/status_item.rs` for the pattern). Verify the
   AppKit side by running it — the `render_panel` example exists for
   exactly this.
5. **The JSON output is versioned.** If a field is added, removed or
   changes meaning, bump `schema_version` in `crates/core/src/schema.rs`,
   mirror the change in `dashboard/src/types.ts`, and update
   `docs/agents.md`.
6. **Every `unsafe` block carries a `// SAFETY:` comment** naming the
   contract it upholds. objc2 makes most of AppKit safe; where it can't,
   say why the call is sound.

## Commits and pull requests

- Commit messages follow the existing history: `feat(tray): …`,
  `fix(serve): …`, `docs: …`, `refactor(core): …`. The body says *why*, and
  names the measurement when there is one.
- Keep a pull request to one change. Split a refactor from the behaviour
  change it enables.
- CI (`.github/workflows/ci.yml`) runs fmt, clippy, the test suite, the
  dashboard lint, test and build, and the bundle script on an Apple Silicon
  runner. It has to be green.
- A tag `vX.Y.Z` runs `.github/workflows/release.yml`, which publishes
  a GitHub Release; cut one with `scripts/release.sh`, never by hand.
- If you are changing what the tray or the dashboard looks like, put a
  screenshot (or the `render_panel` PNGs) in the PR.

## Reporting bugs

Use the bug report template — it asks for the vitals version, macOS
version, chip, reproduction steps, and expected versus actual behaviour
separately, because each of those has turned out to matter. The most
useful thing you can attach is the output of `vitals snapshot` — it
carries the chip, the core layout and the macOS-visible state the bug
happened under.

## Security

See [SECURITY.md](SECURITY.md). Please don't open a public issue for a
vulnerability.
