# Measured idle budget

The design's sequencing rule: ship the text-only tray and prove the budget
holds *before* adding custom drawing. If a later change regresses this, the
regression is attributable to that change rather than to everything at once.

> **These are the Task 16 figures, kept as the point-in-time baseline they
> were taken as. The binary size below is superseded — Task 19 later embedded
> the dashboard into the executable. For the finished product's numbers see
> [Final figures](#final-figures-after-the-dashboard-was-embedded) at the
> bottom of this file.**

**Machine:** Apple M1 Pro (MacBookPro18,3), macOS 26.5
**Measured:** 2026-09-08, release build (`lto = "fat"`, `opt-level = "s"`,
`strip = true`), menu closed and display awake unless stated otherwise.

| Target | Measured | |
|---|---|---|
| Idle CPU < 0.3% | **0.167%** — 0.10s of CPU in 60s | pass |
| Memory < 25 MB | **15.9 MB** physical footprint (peak 17.2) | pass |
| Binary < 6 MB | **0.87 MB** | pass |
| Threads 3–4 | **5** | see below |
| Parked across display sleep: cumulative CPU essentially unchanged | **0.02s across ~40s asleep** (0.05%), against 0.15% awake | pass |

For comparison, `vitals serve` on the same machine: 0.22s of CPU per 30s of
1 Hz polling of `/api/snapshot`, and effectively nothing once idle for 10s
and parked. See [The server, honestly](#the-server-honestly) below — that
0.22s figure measures one endpoint, not what an open dashboard actually
does.

## Two places the plan's method was wrong

**`vitals top` is the wrong instrument for this.** The plan measured the tray
with `vitals top -n 20 | jq 'select(.name=="vitals")'`. That cannot work, for
two independent reasons, both confirmed against a live tray:

1. It selects by name, and the measuring process is *also* called `vitals`.
   The single row it returned was the `top` invocation itself at 6.3% CPU —
   not the tray. The check would fail on a healthy tray while reporting a
   number describing the wrong process.
2. The tray does not appear in the ranking at all. At ~0% CPU it is nowhere
   near the top 20, so the output is empty — and an empty result asserts
   nothing. Even with (1) fixed, a healthy tray and a missing tray look
   identical.

A ranking tool cannot measure one known process that is supposed to be
invisible. Everything above is instead cumulative CPU time for the tray's own
pid across a fixed window (`ps -o time= -p <pid>`), which is the method
`crates/core/tests/park_cost.rs` already uses via `getrusage`.

**RSS is the wrong memory number on macOS.** `ps -o rss=` reports 42 MB for
the tray, against a 15.9 MB physical footprint. The difference is shared
framework text — AppKit, Foundation, CoreGraphics — which is counted against
every process that links it and is not a cost this app imposes. Physical
footprint (`vmmap --summary`) is what Activity Monitor shows and what
reflects real memory pressure, so it is the number reported above.

Worth knowing, because it applies to the product and not just to this
measurement: `vitals top`'s `mem_mb` is RSS (`crates/core/src/procs.rs:123`,
from `sysinfo`'s `memory()`). For a framework-linked GUI process it will read
roughly 2.5x higher than Activity Monitor does, and summing `mem_mb` across
processes can exceed physical RAM, because shared pages are counted once per
process. That is the same convention `ps` uses and it is defensible, but it
is not what a user comparing against Activity Monitor expects.

## Notes

**Threads: 5, not the 3–4 the plan guessed.** Stable across five samples
taken two seconds apart (a freshly launched process shows 4 for a moment).
The plan's figure was an estimate, not a requirement, and nothing here is
load-bearing on it. Incidentally this cross-validates the process table:
`vitals`' own `threads` field, which comes from `libproc`'s `pti_threadnum`,
agreed with `ps -M` on all five samples.

**The park is real, and so is the notification path.** Instrumenting the
workspace handlers and running `pmset displaysleepnow` printed
`is_main=true` for both the sleep and the wake, confirming NSWorkspace
delivers on the main thread — an assumption those handlers rely on that had
never been checked, and the same kind of assumption that caused this
project's one main-thread bug. Across the sleep window the tray used 0.02s
of CPU in ~40 seconds, about a third the per-second rate of the awake tray.

**Go for Task 17.** Every budget row passes, so the custom drawn panel can
proceed. If it regresses any row, this file is the baseline to diff against.

## Task 17 re-measurement: the custom-drawn panel

> Also a point-in-time reading, taken before the dashboard was embedded. Its
> binary-size row is superseded by [Final figures](#final-figures-after-the-dashboard-was-embedded).

Same machine and method as above, release build, menu **closed** for the
entire run (the panel view exists but is never mounted on screen, since it is
only added to the window when the dropdown opens). `vitals` was launched and
left alone; `ps -o time= -p <pid>` was read once shortly after launch and
again after it had run for a further ~212s, so the delta excludes the
few-hundred-millisecond startup burst (process creation, `Sampler::new`,
`NSMenu`/`NSStatusItem`/`PanelView` construction) that a from-zero reading
would otherwise fold into a strict-idle number.

| Target | Before (Task 16) | After (Task 17) | |
|---|---|---|---|
| Idle CPU < 0.3% | 0.167% | **~0.19%** — 0.40s of CPU over 212s, menu closed | pass |
| Memory < 25 MB | 15.9 MB physical footprint (peak 17.2) | **16.1 MB** physical footprint (peak 17.3) | pass |
| Binary < 6 MB | 0.87 MB | **0.87 MB** (910,432 bytes) — unchanged | pass |
| Threads 3–4 (baseline observed 5) | 5 | **5** | unchanged |

The small CPU and footprint deltas are consistent with what a closed-menu run
should cost: one extra `NSMenuItem`, one extra `NSView` subclass instance and
its `RefCell<PanelState>` (an empty `Vec<f32>` and a `Ring<f32>` of capacity
60, none of it populated while the menu is closed), and nothing on the poll
path changed. `drawRect:` is never invoked and `PanelView::update` is never
called while `menu_open` is false, so the panel adds a fixed, one-time
allocation cost and no recurring one. Both readings land within the
noise band of the Task 16 baseline: `ps`'s CPU-time field is quantized to
centiseconds, so a ~0.02–0.03 percentage-point wobble at this magnitude is
expected sampling noise rather than a real regression, and it is an order of
magnitude below the 0.3% ceiling either way.

Not re-measured by that pass: the parked-across-display-sleep number
(unchanged code path; Task 17 touches nothing on it).

### Menu open, measured

The menu-open case was left open above as needing "real AppKit UI ... which
this environment cannot do". It can be driven, and it matters more than the
closed case: an open dropdown is the only state that both samples at 1 Hz and
draws, and the run loop is in `NSEventTrackingRunLoopMode` throughout — the
mode in which a default-mode timer silently stops firing, which is a bug this
project has already shipped once.

Harness: two one-shot `NSTimer`s registered in `NSRunLoopCommonModes`, the
first calling `performClick` on the status item button to open the menu, the
second calling `cancelTracking` 30s later, with a counter incremented in
`drawRect:`. Measured on the release build, then removed.

| | measured |
|---|---|
| Redraws while the menu was open ~30s | **30** — i.e. 1 Hz, exactly the menu-open cadence |
| CPU, menu open, 26s | **1.04%** |
| Redraws in the 60s *after* the menu closed | **0** |
| CPU, settled, menu closed, 58s | **0.190%** (baseline 0.167%) |

Three things this establishes that reasoning could not. The panel really does
update while the menu is open, so the common-modes timer registration is
doing its job in tracking mode. The panel really does stop when the menu
closes — zero redraws in a full minute, which is the claim the section above
makes on inspection alone. And the cost returns to the idle baseline
afterwards rather than staying elevated, so nothing is left running.

An open dropdown costs about 6x idle. That is the intended trade and it is
bounded by how long a user holds the menu open, but it is the number to watch
if the panel ever gains animation: at 1 Hz the drawing is nearly free next to
the sampling, and that stops being true if redraws are decoupled from
samples.

## Final figures, after the dashboard was embedded

The numbers above were taken before Task 19 embedded the built React
dashboard into the binary via `include_dir!`, so the 0.87 MB binary figure
is superseded. Re-measured on the finished product, same machine and method:

| Target | Task 16 | Final | |
|---|---|---|---|
| Idle CPU < 0.3% | 0.167% | **0.183%** — 0.11s over 60s | pass |
| Memory < 25 MB | 15.9 MB | **17.2 MB** physical footprint | pass |
| Binary < 6 MB | 0.87 MB | **1.18 MB** (1,175,040 bytes) | pass |

The binary grew by ~200 KB, which is the gzip-era cost of carrying the whole
dashboard — HTML, CSS and a 209 KB JS bundle — inside the executable so that
`vitals serve` has no runtime dependency on a build directory. Still a sixth
of the ceiling. Idle CPU and footprint moved within noise; neither the
dashboard's assets nor the panel cost anything while nothing is looking at
them, which is the property the whole design is built around.

## The server, honestly

Two corrections to the `vitals serve` line near the top of this file, both
found by the final whole-branch review.

**"0.22s per 30s" measured only `/api/snapshot`.** The shipped dashboard also
polls `/api/top` and `/api/pressure` every 5 seconds, and each of those walks
the whole process table. Measured on the real poll pattern:

| | CPU per 30s of dashboard polling |
|---|---|
| As first written | **2.09s (~7%)** |
| After the review's fixes | **0.93s (~3.1%)** |

The bulk of that saving was `/api/pressure` standing up a second
`macmon::Sampler` on every request — about half a second of setup — and
sampling the SoC concurrently with the server's own background worker. It now
evaluates from the snapshot the worker already cached. What remains is two
process-table enumerations per 5-second tick, which is the honest cost of the
questions being asked. An open dashboard is an active state; the design
promise is that a *closed* one costs nothing, and that still holds.

**"No measurable CPU at all" was slightly too strong.** The server's cache
thread wakes every 250ms regardless, so a parked, idle server still costs
about 0.01s per 60s. That is 0.017%, far below anything that matters, but it
is not zero, and it is the one loop in the product that never parks.

**Update (unreleased): that wakeup is removed, not yet re-measured.** The
cache thread no longer polls on a 250ms timer. It blocks on the sampler
channel, with a timeout only at the park deadline (10s after the last
accepted request); once parked it blocks with no timeout at all, and the
next accepted request unparks the sampler directly, so the sample that
produces is what wakes it. The 250ms wakeup — and with it the ~0.017%
above — is therefore expected to be eliminated. That is an expectation
from the mechanism, not a measurement: it has not yet been re-measured
on hardware, so no new idle figure is claimed here, and the 0.017%
remains the last measured value for the pre-change build. It also does
not by itself explain or settle the ~0.31% Icon-mode idle reading at the
end of this file, whose contributing factors were never separated; only
the clean re-measurement described there can say what idle costs now.

## Idle cost depends on how busy the machine is

The same installed binary, measured twice:

| Conditions | Idle CPU |
|---|---|
| Quiet machine | **0.183%** over 60s |
| Load average 55-84 | **0.267%** over 180s |

Both pass the 0.3% ceiling, but the second is close to it, and no code
changed between them. Sampling costs more per unit of work on a contended
machine — more context switches, colder caches. Worth stating plainly because
it cuts against the grain of the measurement: the tool is at its most
expensive exactly when the machine is already struggling, which is exactly
when someone is looking at it. Every other figure in this file was taken on a
relatively quiet machine and should be read as a floor rather than a
guarantee.

## The tray can now host the dashboard, and that changes what "idle" means

The tray's "Open Dashboard" item (and the Finder-reopen handler behind a
double-click) starts `serve::run` on a thread **inside the tray process**
rather than spawning a child. That keeps the lifetime honest — quitting
vitals takes the dashboard with it — but it means the tray process has two
states worth measuring, not one.

| State | Measured |
|---|---|
| Never asked for the dashboard: no listener, one sampler | **0.200%** — 0.24s over 120s |
| Dashboard open in Chrome, polling at 1 Hz / 5 s | **3.68%** — 2.21s over 60s |

Both taken on the same build at load average 37-69, which is why the idle
figure sits above the 0.183% quiet-machine baseline and below the 0.267%
measured at load 55-84 — it is the same load-dependence documented above,
not a regression from this feature.

Two things the first row is deliberately making a claim about. The listener
count is zero until someone asks, so the on-demand path really is on-demand:
a tray that is only ever a tray pays nothing for the dashboard's existence.
And thread count returns to 5, the same as before this feature — an
8-thread reading taken in the first 60 seconds after launch is the startup
transient, not the steady state, the same way the very first CPU window is.

The second row is not a regression either: it is the cost of an open
dashboard, which [The server, honestly](#the-server-honestly) already prices
at ~3.1% for a standalone `vitals serve` under load. Folding the server into
the tray did not make it cheaper or dearer; it moved where it lives.

## The dashboard window, and why it is a separate process

The first native window (`WKWebView` inside the tray process) was measured
on the installed build, `footprint -p` physical footprint, after opening
the dashboard once and closing it with ⌘W:

| | Before ever opening | Window open | After close |
|---|---|---|---|
| Tray process | 17 MB | 36 MB | **43 MB** |
| `com.apple.WebKit.GPU` | — | 27 MB | **13 MB, still running** |
| `com.apple.WebKit.Networking` | — | 7 MB | **6 MB, still running, three keep-alive sockets to :9876 still open** |
| `com.apple.WebKit.WebContent` | — | 77 MB | exited |
| Tray CPU | 0.2% | 3.6% | 0.1% |

Tearing the `WKWebView` down on close (rather than navigating it to
`about:blank`) did free the WebContent process, but nothing else: the
Networking and GPU helpers are per-app singletons that no public API ends,
and WebKit's UI-process side stays loaded in whichever process created a
web view. Net: a tray that had shown the dashboard once carried ~62 MB
more than one that never had, for the rest of its life. That is the one
number this product exists to keep small, so the window moved out of the
tray into a `vitals window` child process that LaunchServices launches
and that exits when its window closes.

Measured the same way on that design (test instances launched by path,
`footprint -p`):

| | Never opened | Window open | After close |
|---|---|---|---|
| Tray process | 18 MB | 17 MB | 17 MB |
| WebKit helpers | — | GPU + Networking + WebContent, owned by the window process | none |
| Sockets to :9876 after close | — | — | only the listener |

The tray's footprint does not move because it never touches AppKit's window
or web-view machinery; the ~90 MB the dashboard genuinely costs while open
is paid by a process that exists only while the window does. The window
process exits within ~11 ms of the tray dying (kqueue `NOTE_EXIT` on the
parent pid — one wakeup, no polling), and a second "Open Dashboard" while
it is up re-fronts it rather than launching a second copy.


## Updates, signing and the login item

Measured on 2026-09-10, Apple M1 Pro, macOS 26.5 (25F71), ad-hoc: the
Developer ID certificate did not exist yet (`security find-identity -v -p
codesigning` lists no "Developer ID Application" identity).

| | Value | Cap |
|---|---|---|
| Stripped binary (`target/release/vitals`) | **1.30 MB** (1,360,064 bytes) | 6 MB |
| `Vitals.app` on disk | 1.32 MB (1,348 KB) | — |
| Tray footprint before the first check | **18 MB** | 25 MB |
| Tray footprint after a check found an update | **18 MB** | 25 MB |
| Tray footprint one minute later | **18 MB** | 25 MB |

The binary grew by ~180 KB over the previous section's 1.18 MB: `flate2`,
`tar`, `sha2` and the updater itself. The check is one `NSURLSession`
created for the request and invalidated after it; `lsof` showed no TCP
socket held by the tray after the check, and a minute later nothing of it
remains, which is the third row. Between checks the only thing that exists
is one `NSTimer` a day with an hour of tolerance. Tray CPU stayed at 0.0%
throughout.

Update end to end (`--update-source http://127.0.0.1:8000/` against a
local `python3 -m http.server` carrying a 0.1.1 release): the tray fetched
`releases/latest` 30 s after launch — one request, nothing else until an
install was asked for. Bill then clicked *Install and Relaunch* from the
dropdown: `SHA256SUMS` and the tarball were fetched, the bundle was
swapped and the new tray was running from `/Applications/Vitals.app`
within the same second (12:22:05 on both the download log and the
bundle's mtime); the old tray exited 0; the new bundle carries only
`com.apple.provenance`, no `com.apple.quarantine`; `codesign --verify
--deep --strict` passes on it; `login-item status` from the new bundle
still says `enabled`, so the registration survived the swap. The running
copy was ad-hoc, so the signature check was skipped with the expected
stderr line. The signing pipeline itself was proven the same day on
GitHub's runner (release.yml run 34542003903, started by hand): the
Developer ID import, hardened-runtime signing, notarization of the app
(Apple took 43 minutes on the team's first submission) and of the DMG
(38 seconds), `stapler validate`, and `spctl -a -t exec` answering
`accepted, source=Notarized Developer ID`. The local signed update and the
`BadSignature` refusal remain **pending** a published signed release to
install as the running copy. The dot's colour on a light and a dark menu bar and the
System Settings listing were not checked by anyone yet and remain
**pending**.

Two footprints that are not the idle number, and why:

| | Value |
|---|---|
| Relaunched 0.1.1 tray, 2 min after Bill's menu + alert interaction | 35 MB (peak 50 MB) |
| Fresh 0.1.0 tray via LaunchServices, before / after / 2 min after its first real GitHub check | 18 / 18 / 18 MB (peak 18 MB) |

The first row is the cost of having shown an `NSAlert` and a menu with an
attributed title — AppKit's window machinery, the same thing the
"Opening the dashboard once" section above measured — not the updater.
The second row is the number that matters for the contract: an unattended
tray stays at 18 MB through the HTTPS check. That check does reach GitHub:
a hand-launched tray with stderr captured printed
`update check failed: https://api.github.com/repos/billsun9305/vitals/releases/latest: HTTP 404`
at the 30 s mark (no release exists yet) and sat at 19 MB.

Login item: `login-item status` from the freshly installed, ad-hoc
re-signed bundle reported `enabled` (the registration survived the
re-sign), `login-item off` → `not-registered`, `login-item on` →
`enabled`, `registeredAtLogin` left at 1; after `make install-app` of the
real build it still reads `enabled`. The System Settings listing and the
dropdown toggle are visual and **pending** the same session at the
screen.

## Menu bar display modes: what the icon costs

The tray now has three presentations — Text (the original digits, still
the default), Icon, and Icon + CPU — chosen from the dropdown and
persisted in `NSUserDefaults`. This section records what the icon modes
are built to cost, and the first on-hardware reading of the Icon mode,
taken on 2026-12-29 (see [Measured, 2026-12-29](#measured-2026-12-29)
at the end). The design properties below still describe the mechanism;
the measurement is one evening's reading, with the caveats stated
there.

What does not change in any mode: the sampler, the cadence, and the rule
that an unchanged display state touches no AppKit. The controller
recomputes one comparable `DisplayState` per sample (mode, icon state,
badge, appearance, title, tooltip) and applies only the fields that
moved. In Text mode that is exactly the old behaviour — one `setTitle:`
when the digits change, and the appearance is not even read.

The icon modes add three things, each bounded:

- **Cached images, rendered once per variant.** Each (state, badge,
  appearance) combination is one 24×18pt `NSImage` built with a drawing
  handler — the SF Symbol tinted by state, the accent update dot
  composited into a corner the canvas always reserves, so the item width
  never moves. Variants are built lazily and cached; at most twenty can
  exist (five states × badge × light/dark), and a tray that never leaves
  Normal builds one or two. There is no animation and no per-tick
  drawing: a state change swaps in an already-rendered image.
- **A tooltip that follows the numbers.** The full status text (CPU,
  memory, level, update availability) is the icon's tooltip and
  accessibility value, so it changes whenever the rounded numbers do —
  most samples. That is one `setToolTip:` and one accessibility-value
  set per such sample, with no menu bar redraw; the image and title are
  only touched when they themselves move. This is the one place the icon
  modes do strictly more per tick than Text, and it is string-setting,
  not drawing or sampling.
- **One appearance read per sample.** So a light/dark flip recolours the
  glyph on the next sample, the button's `effectiveAppearance` is read
  once per tick in the icon modes. It is a property read on an object
  already in hand, in the same class as the per-tick power-source read;
  if the appearance has not changed, nothing is written.

The level computation itself is arithmetic over the snapshot the tick
already has — the panel's 70%/90% thresholds, the kernel memory-pressure
and thermal signals, and a three-sample streak counter for CPU. It does
not call `pressure::evaluate`, which walks the process table to name
suspects; that stays dropdown/dashboard work.

### Measured, 2026-12-29

First on-hardware reading, taken the evening of 2026-12-29 on the
M1 Pro above (MacBook Pro), running the released 0.2.0 build with the
dashboard closed and the tray idle. Method: Activity Monitor's
cumulative CPU time for the tray process, read at the start and end of
a fixed window — the same cumulative-time idea as the `ps -o time=`
readings above, taken from Activity Monitor rather than the shell.

| Mode | Measured |
|---|---|
| Icon | **~0.31%** — 0.54s of CPU over a 176s window, dashboard closed, tray idle |
| Text | ~0.57% — 1.00s over 175s, **not a clean reading** (see below; superseded by the 2026-12-30 re-measurement) |

Read the Icon figure against the 0.1.0-era baseline of ~0.19%
(the Task 17 and final-figures readings above): 0.31% sits above that
baseline and just above the 0.3% ceiling the earlier sections pass
against. That gap should not be laid on the icon modes without more
evidence. The leading suspect was the macmon 0.13 upgrade that shipped
in the same release — it reads more counters than the version behind
the 0.19% baseline (total power now includes memory, per the 0.2.0
changelog) — but that was a hypothesis, not a finding: nothing then
separated macmon's share from the display modes', machine load that
evening, or plain run-to-run noise. The clean Text re-measurement
below weakens that hypothesis considerably.

The Text figure from that evening cannot settle the comparison
either. During that window the user was switching display modes and
installing, and two copies of Vitals were running at once, so the
0.57% is inflated by activity that is not steady-state Text idle. It
is kept here for the record and superseded by the clean reading
below; it supports no conclusion that Icon is cheaper than Text.

### Re-measured clean, 2026-12-30

Text mode, re-measured on the same M1 Pro on 2026-12-30,
15:35–17:03 PST, running the installed 0.2.x build: one copy of
Vitals, dashboard closed, menu closed, nothing switched or installed
mid-window, and the window includes a stretch with the Mac locked —
as close to pure idle as this machine gets. Same Activity Monitor
cumulative-CPU-time method: **1:22.66 → 1:33.17, i.e. 10.51s of CPU
over 5,263s ≈ 0.20%**, inside the 0.3% budget.

Two cautions on comparing this with the Icon reading above. The
windows differ by a factor of thirty (5,263s against 176s), and the
short window is far more exposed to a single burst — one update
check, one load spike — landing inside it; the long window also
includes locked, display-off time the short one does not. So this
pair of numbers does **not** establish that Text is cheaper than
Icon, or the reverse. What it does establish is that steady-state
idle on the current build, macmon 0.13 included, sits at ~0.20% over
a long window — essentially the 0.1.0-era ~0.19% baseline. The
macmon-counters hypothesis for a rise over that baseline therefore
looks much weaker than it did on 2026-12-29: if the extra counters
cost anything at idle, it is below what this measurement can see,
and the 0.31% Icon figure is more plausibly short-window noise or
that evening's machine load. That remains an inference, not a
separation of causes; a long-window Icon reading would settle it.

**Still pending.** A clean long-window re-measurement of Icon and
Icon + CPU on the M1 Pro above, release build, menu and dashboard
closed, one copy of Vitals running and nothing being switched or
installed mid-window: cumulative CPU time for the tray pid
(`ps -o time= -p <pid>`, or Activity Monitor as above) over a fixed
window in each mode on a quiet machine, then `vmmap --summary`
footprint in Icon mode after forcing a warning state (so a second
cached variant exists). That run is what would separate the modes
from each other and confirm whether the 0.31% Icon reading was
short-window noise. The visual side — glyph size and tint on light
and dark menu bars, the badge dot's placement, the rectangle
variants reading as warning/critical at menu bar size — likewise
needs eyes on a real menu bar, which CI cannot provide.
