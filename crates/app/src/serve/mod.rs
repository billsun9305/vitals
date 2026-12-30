//! Localhost HTTP face. Bound to 127.0.0.1 only, no auth, no `--host` flag
//! to regret later.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_http::{Header, Response, Server};
use vitals_core::cadence::Cadence;
use vitals_core::host::{load_avg, uptime_s};
use vitals_core::sample::{spawn_sampler, Recv, SAMPLER_STOPPED};
use vitals_core::schema::{build_snapshot, now_rfc3339, Snapshot, SnapshotInputs};
use vitals_core::sysctl::mem_pressure_level;
use vitals_core::thermal::thermal_state;

#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    Index,
    Snapshot,
    Top,
    Pressure,
    Version,
    Asset(String),
    NotFound,
}

/// Decode `%XX` percent-escapes in a request path. Hex digits are matched
/// case-insensitively (`%2e` and `%2E` decode the same), so this alone
/// collapses one whole family of traversal-by-encoding tricks. A malformed
/// `%` sequence (missing or non-hex digits, or a `%` with fewer than two
/// bytes left in the string) is passed through untouched rather than
/// rejected outright: it can never *produce* a `..` or `\`, which is the
/// only thing `route()` cares about, so treating it strictly is unnecessary.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h * 16) + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Pure request routing.
///
/// The path is percent-decoded *before* the traversal check, so an encoded
/// form like `%2e%2e` (any hex case) is caught exactly like a literal `..`.
/// Backslash is rejected outright too — Unix path lookups do not treat it as
/// a separator, but nothing here needs to permit it in a legitimate asset
/// path, and rejecting it removes a whole class of "does the underlying
/// matcher treat `\` as `/`" questions before they can matter.
///
/// This check is defence in depth, not the defence: `assets::serve` only
/// ever resolves a path against the fixed set of files embedded at compile
/// time (`include_dir!`), so there is no filesystem to escape to even if a
/// `..` slipped through here. See `assets.rs`.
pub fn route(path: &str) -> Route {
    let path = path.split('?').next().unwrap_or("");
    let decoded = percent_decode(path);
    if decoded.contains("..") || decoded.contains('\\') {
        return Route::NotFound;
    }
    match decoded.as_str() {
        "/" | "/index.html" => Route::Index,
        "/api/snapshot" => Route::Snapshot,
        "/api/top" => Route::Top,
        "/api/pressure" => Route::Pressure,
        "/api/version" => Route::Version,
        p if p.starts_with('/') && p.len() > 1 => {
            Route::Asset(p.trim_start_matches('/').to_string())
        }
        _ => Route::NotFound,
    }
}

fn json_header() -> Header {
    Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap()
}

/// Build a `{"error": "..."}` body with the message properly JSON-escaped,
/// so an error string containing a `"` or `\` still produces valid JSON —
/// every agent-facing response on this server is contractually valid JSON.
/// `/api/version`: the build that is answering, so the dashboard (or any
/// agent) can say which Vitals it is talking to without spawning
/// `vitals --version`. Carries `schema_version` like every other response.
pub(super) fn version_body() -> String {
    serde_json::json!({
        "schema_version": vitals_core::schema::SCHEMA_VERSION,
        "version": env!("CARGO_PKG_VERSION"),
    })
    .to_string()
}

pub(super) fn error_body(e: &str) -> String {
    // `schema_version` on the error too: the contract in docs/agents.md is
    // that EVERY response carries it, and an agent that mistypes an endpoint
    // should get a structured answer rather than something it cannot parse.
    serde_json::json!({
        "schema_version": vitals_core::schema::SCHEMA_VERSION,
        "error": e,
    })
    .to_string()
}

/// Reject requests whose `Host` is not loopback.
///
/// The listener is bound to 127.0.0.1, which stops direct remote connections
/// but not DNS rebinding: a page on an attacker's domain can re-resolve that
/// domain to 127.0.0.1 and have the victim's own browser make the request,
/// from which it would read the full process table — every running
/// application's name — plus the machine model and uptime. The browser sends
/// the attacker's hostname in `Host`; a real local client sends localhost.
/// One comparison closes it.
fn host_is_local(request: &tiny_http::Request) -> bool {
    let mut hosts = request.headers().iter().filter(|h| h.field.equiv("Host"));
    let host = hosts.next().map(|h| h.value.as_str().to_string());
    // Two Host headers is not a shape any real client produces; it is what
    // request smuggling looks like, and picking either one is a guess. A
    // security check resolves ambiguity as no.
    if hosts.next().is_some() {
        return false;
    }

    host_is_loopback(host.as_deref())
}

/// Reject requests carrying a non-loopback `Origin`.
///
/// The `Host` check stops a rebinding page *reading* the process table,
/// but it does not stop an ordinary page on any site from *triggering*
/// work: `fetch("http://127.0.0.1:9876/api/top", {mode: "no-cors"})`
/// sends a perfectly local `Host`, and the response being unreadable
/// does not matter when the point is to make the server enumerate every
/// process, over and over, on its single request thread — starving the
/// dashboard behind it. A browser always labels such a request with the
/// page's `Origin`, so a non-loopback one is refused before any work is
/// done (and before it can keep the sampler awake: see the request loop).
/// The dashboard itself is same-origin, so its `Origin` is loopback;
/// local tools like curl send no `Origin` at all and are let through,
/// exactly as with a missing `Host`.
fn origin_is_local(request: &tiny_http::Request) -> bool {
    let mut origins = request.headers().iter().filter(|h| h.field.equiv("Origin"));
    let origin = origins.next().map(|h| h.value.as_str().to_string());
    // Two Origin headers is the same ambiguity as two Host headers, and
    // gets the same answer.
    if origins.next().is_some() {
        return false;
    }
    origin_is_loopback(origin.as_deref())
}

/// The decision `origin_is_local` makes, over the header value alone,
/// split out for the same reason `host_is_loopback` is: a
/// `tiny_http::Request` cannot be constructed in a unit test.
///
/// A serialized origin is `scheme://authority` and nothing else — no
/// path, query, fragment or userinfo — so anything carrying one is not a
/// shape a browser sends and is refused rather than parsed leniently.
/// That also refuses the opaque origin `null` (sandboxed frames,
/// `file:` pages), which is precisely a page that must not be able to
/// trigger work here.
fn origin_is_loopback(origin: Option<&str>) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    if authority.is_empty() || authority.contains(['@', '/', '?', '#', ' ']) {
        return false;
    }
    host_is_loopback(Some(authority))
}

/// Only `GET` is served. Every route here is a read; a `POST` (the other
/// shape a cross-site page can send without a preflight) has no meaning
/// and is refused rather than routed as if it were a read.
fn method_allowed(method: &tiny_http::Method) -> bool {
    *method == tiny_http::Method::Get
}

/// The decision `host_is_local` makes, over the header value alone.
///
/// Split out because a `tiny_http::Request` cannot be constructed in a unit
/// test, and this is the part worth pinning: every case below is a shape a
/// rebinding attack or a real client actually sends.
fn host_is_loopback(host: Option<&str>) -> bool {
    match host {
        // A missing Host is HTTP/1.0 or a hand-rolled client, not a browser.
        None => true,
        Some(h) => match strip_port(h) {
            None => false,
            Some(name) => {
                // A trailing dot is the legal fully-qualified form of the
                // same name.
                let name = name.strip_suffix('.').unwrap_or(name);
                name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "::1"
            }
        },
    }
}

/// Host header minus its port, handling bracketed IPv6.
///
/// Splitting on the last `:` is wrong for `[::1]`, which contains colons of
/// its own: it yielded `[:` and refused a legitimate local client. Brackets
/// delimit the address, so read to `]` when present; otherwise only treat a
/// trailing `:digits` as a port, so a hostname containing a stray colon is
/// not silently truncated into something that might compare equal.
fn strip_port(host: &str) -> Option<&str> {
    if let Some(rest) = host.strip_prefix('[') {
        // `[addr]` or `[addr]:port` and nothing else. Reading to the first
        // `]` and discarding the tail would admit `[::1].evil.com`, whose
        // literal prefix is attacker-chosen; the tail has to be checked.
        let (addr, tail) = rest.split_once(']')?;
        return is_port(tail).then_some(addr);
    }
    match host.rsplit_once(':') {
        // Only a trailing `:digits` is a port. A hostname carrying some other
        // colon is left whole rather than truncated into something that might
        // compare equal to a local name.
        Some((name, port)) if is_port(&format!(":{port}")) => Some(name),
        Some(_) => None,
        None => Some(host),
    }
}

/// Empty, or `:` followed by at least one digit and nothing else.
fn is_port(tail: &str) -> bool {
    match tail.strip_prefix(':') {
        None => tail.is_empty(),
        Some(digits) => !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
    }
}

/// How long a computed `/api/top` or `/api/pressure` body is reused.
///
/// Both walk the whole process table (~200 ms of the single request
/// thread), and the dashboard asks every 5 s, so 2 s of reuse is
/// invisible to it while capping how often *anyone* — a second tab, an
/// agent polling hard, a page that somehow got past the Origin check —
/// can make the server do that work: at most once per endpoint per 2 s,
/// however fast the requests arrive.
const EXPENSIVE_TTL: Duration = Duration::from_secs(2);

/// One computed response body, reused for `EXPENSIVE_TTL`.
///
/// Errors are not cached: a failed computation is retried on the next
/// request rather than replayed for the rest of the window.
struct BodyCache {
    entry: Mutex<Option<(Instant, String)>>,
}

impl BodyCache {
    fn new() -> Self {
        Self {
            entry: Mutex::new(None),
        }
    }

    /// The cached body if it is still fresh at `now`, else `compute`'s
    /// result, cached from `now`. The lock is held across `compute`:
    /// the request loop is single-threaded, so nothing else can be
    /// waiting on it, and holding it is what makes concurrent callers
    /// coalesce onto one computation instead of stampeding.
    fn get_or_compute_at(
        &self,
        now: Instant,
        compute: impl FnOnce() -> Result<String, String>,
    ) -> Result<String, String> {
        let mut entry = self.entry.lock().unwrap();
        if let Some((at, body)) = &*entry {
            if now
                .checked_duration_since(*at)
                .is_some_and(|age| age < EXPENSIVE_TTL)
            {
                return Ok(body.clone());
            }
        }
        let body = compute()?;
        *entry = Some((now, body.clone()));
        Ok(body)
    }
}

/// How old the newest successful sample may be before the snapshot is
/// refused instead of served.
///
/// The sampler ticks once a second while anyone is watching, so 10 s
/// without a success is ten missed ticks: the sampler is failing (or
/// its thread died), and the cached snapshot has stopped describing
/// the machine. Serving it anyway — with a fresh-looking 200 — is how
/// a dashboard ends up confidently displaying last minute's machine.
/// Past this age `/api/snapshot` and `/api/pressure` answer 503 with
/// the reason, and the dashboard shows its error state instead.
///
/// The same gate covers the parked sampler: after 10 s with no
/// requests the sampler parks to cost nothing, so the first request
/// after a long idle also finds a stale snapshot, gets the 503, and
/// the next poll (the request itself unparked the sampler) is fresh.
/// A second of "connecting" on reopening the dashboard is the honest
/// price of not presenting old data as live.
const STALE_AFTER: Duration = Duration::from_secs(10);

/// Why a cached snapshot may not be served.
#[derive(Debug, PartialEq, Eq)]
enum FreshnessError {
    /// No sample has ever landed.
    WarmingUp,
    /// Samples landed once, but the newest success is this old.
    Stale(Duration),
}

/// Decide whether `latest` may be served at `now`, given when the last
/// sample succeeded. Generic over the payload so the decision — the
/// part worth pinning — is testable without fabricating a `Snapshot`.
fn freshness<T>(
    latest: Option<T>,
    last_success: Option<Instant>,
    now: Instant,
) -> Result<T, FreshnessError> {
    match (latest, last_success) {
        (Some(snapshot), Some(at)) => {
            let age = now.checked_duration_since(at).unwrap_or(Duration::ZERO);
            if age <= STALE_AFTER {
                Ok(snapshot)
            } else {
                Err(FreshnessError::Stale(age))
            }
        }
        // A snapshot with no success time cannot happen (they are stored
        // together), and a success time with no snapshot neither; both
        // resolve as "nothing trustworthy to serve yet".
        _ => Err(FreshnessError::WarmingUp),
    }
}

/// How long after the last accepted request the sampler is parked.
///
/// The same 10 s as [`STALE_AFTER`], but a different rule: that one
/// decides when a snapshot is too old to serve, this one decides when
/// nobody is watching and sampling should stop costing anything. They
/// are separate constants so tuning one cannot silently retune the
/// other.
const PARK_AFTER_IDLE: Duration = Duration::from_secs(10);

/// How the cache thread should wait for the sampler's next result.
#[derive(Debug, PartialEq, Eq)]
enum CacheWait {
    /// Someone has asked recently: block on the sampler channel for at
    /// most this long, then re-check whether anyone still is.
    For(Duration),
    /// Nobody has asked for [`PARK_AFTER_IDLE`]: park the sampler and
    /// block on the channel with no timeout at all. The next accepted
    /// request unparks the sampler (see the request loop), and the
    /// sample that produces is what wakes this thread — there is no
    /// timer left to wake it for any other reason.
    Indefinite,
}

/// The cache thread's wait, from when the last accepted request landed.
///
/// The timeout is the time remaining until the park deadline
/// (`last_request + PARK_AFTER_IDLE`), never a fixed poll interval:
/// while anyone is watching, samples arrive about once a second and
/// wake the thread long before the deadline; when they stop asking,
/// the thread wakes once at the deadline, finds `last_request`
/// unchanged, and parks. A request that lands during the wait moves
/// `last_request`, so the wake at the old deadline recomputes a later
/// one instead of parking under a live dashboard.
fn cache_wait(last_request: Instant, now: Instant) -> CacheWait {
    match (last_request + PARK_AFTER_IDLE).checked_duration_since(now) {
        Some(remaining) if !remaining.is_zero() => CacheWait::For(remaining),
        _ => CacheWait::Indefinite,
    }
}

/// Latest snapshot, refreshed by a background sampler while anyone is watching.
struct Cache {
    latest: Mutex<Option<Snapshot>>,
    /// When the sampler last produced a sample. The staleness gate
    /// reads this, not the snapshot's own timestamp string.
    last_success: Mutex<Option<Instant>>,
    /// The sampler's most recent failure, kept so a stale 503 can say
    /// *why* sampling stopped instead of only that it did. Cleared on
    /// the next success.
    last_error: Mutex<Option<String>>,
    last_request: Mutex<Instant>,
    top: BodyCache,
    pressure: BodyCache,
}

impl Cache {
    /// The cached snapshot if it is still fresh, else the 503 body
    /// explaining why not. Shared by `/api/snapshot` and
    /// `/api/pressure`, which must agree on what "current" means.
    fn fresh_snapshot(&self) -> Result<Snapshot, String> {
        let latest = self.latest.lock().unwrap().clone();
        let last_success = *self.last_success.lock().unwrap();
        freshness(latest, last_success, Instant::now()).map_err(|e| match e {
            FreshnessError::WarmingUp => "warming up".to_string(),
            FreshnessError::Stale(age) => match &*self.last_error.lock().unwrap() {
                Some(error) => format!(
                    "sampler stale: no successful sample for {}s (last error: {error})",
                    age.as_secs()
                ),
                None => format!("sampler stale: no successful sample for {}s", age.as_secs()),
            },
        })
    }
}

/// Open the dashboard, starting a server only if one is not already there.
///
/// `run` alone cannot do this: it binds first, so a second invocation dies
/// with "Address already in use" — which is exactly the case the `dashboard`
/// verb's help text promises to handle ("start the server if needed"). Probe
/// the port first; if something is already serving, just point the browser at
/// it and return.
/// The port every face of the dashboard agrees on.
///
/// The CLI's `serve` and `dashboard` flags and the tray's menu item all read
/// this. It was a bare `9876` in three places, which is three chances to
/// change one and not the others.
pub const DEFAULT_PORT: u16 = 9876;

/// Guarantee a vitals dashboard is answering on `port`, starting one inside
/// this process if the port is free.
///
/// This is what the tray's "Open Dashboard" item calls. The tray is a
/// long-lived process that already owns a sampler, so a server started here
/// lives and dies with the menu bar item rather than being orphaned as a
/// child process — quitting vitals takes the dashboard with it.
///
/// Returns the address to point a browser at.
pub fn ensure_running(port: u16) -> Result<String, String> {
    let addr = format!("127.0.0.1:{port}");
    let sock: std::net::SocketAddr = addr
        .parse()
        .map_err(|e| format!("bad address {addr}: {e}"))?;
    match probe(&sock) {
        Probe::Vitals => return Ok(addr),
        Probe::Stranger => {
            return Err(format!(
                "Port {port} is already in use by another program, so the \
                 dashboard cannot start. Quit whatever is using it, or run \
                 `vitals serve --port <other>` from a terminal."
            ))
        }
        Probe::Free => {}
    }

    std::thread::spawn(move || {
        // A bind failure here is reported by the readiness loop below timing
        // out, which is the message the user can act on; the raw error would
        // arrive on a thread with nowhere to show it.
        let _ = run(port, false);
    });

    // `run` binds within milliseconds of this thread starting, and answers
    // 503-with-a-schema-version before its first sample lands, so readiness
    // does not wait on the sampler. The generous ceiling is for a machine
    // under the kind of load this app exists to diagnose.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if probe(&sock) == Probe::Vitals {
            return Ok(addr);
        }
        // A failed probe against an unbound port is a refused connect on
        // loopback — microseconds — so polling tightly here costs nothing
        // and is the difference between a ~10ms and a ~31ms main-thread
        // block for the tray's menu item.
        std::thread::sleep(Duration::from_millis(2));
    }
    Err(format!("the dashboard did not come up on port {port}"))
}

pub fn run_dashboard(port: u16) -> Result<(), String> {
    let addr = format!("127.0.0.1:{port}");
    let sock = addr
        .parse()
        .map_err(|e| format!("bad address {addr}: {e}"))?;
    match probe(&sock) {
        Probe::Vitals => {
            println!("vitals already serving http://{addr}");
            open_in_browser(&addr);
            Ok(())
        }
        Probe::Free => run(port, true),
        Probe::Stranger => Err(format!(
            "port {port} is held by something that is not vitals; \
             stop it, or pick another port with --port"
        )),
    }
}

/// What is on the port.
#[derive(Debug, PartialEq, Eq)]
enum Probe {
    /// Nothing is listening; we can bind it ourselves.
    Free,
    /// A vitals server, which the browser can be pointed at.
    Vitals,
    /// Something is listening, but it did not answer like vitals.
    Stranger,
}

/// Ask whoever holds `addr` whether they are vitals.
///
/// A successful connect only proves *something* is there. Opening a browser
/// at an unidentified local service would hand it the user's attention under
/// the URL they associate with this app — and whatever session cookies that
/// origin already holds. One request settles it: only vitals answers
/// `/api/snapshot` with a schema version (a warming-up vitals answers 503
/// with one too, which is still an identification).
fn probe(addr: &std::net::SocketAddr) -> Probe {
    use std::io::{Read, Write};
    let timeout = std::time::Duration::from_millis(300);
    let Ok(mut s) = std::net::TcpStream::connect_timeout(addr, timeout) else {
        return Probe::Free;
    };
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    let req = b"GET /api/snapshot HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    if s.write_all(req).is_err() {
        return Probe::Stranger;
    }
    // Bounded read: an unknown listener must not be able to stream into this
    // buffer indefinitely, and the marker appears in the first few bytes of
    // the body either way.
    let mut buf = [0u8; 2048];
    let mut n = 0;
    while n < buf.len() {
        match s.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    if String::from_utf8_lossy(&buf[..n]).contains("\"schema_version\"") {
        Probe::Vitals
    } else {
        Probe::Stranger
    }
}

pub(crate) fn open_in_browser(addr: &str) {
    let _ = std::process::Command::new("open")
        .arg(format!("http://{addr}"))
        .status();
}

pub fn run(port: u16, open_browser: bool) -> Result<(), String> {
    let cache = Arc::new(Cache {
        latest: Mutex::new(None),
        last_success: Mutex::new(None),
        last_error: Mutex::new(None),
        last_request: Mutex::new(Instant::now()),
        top: BodyCache::new(),
        pressure: BodyCache::new(),
    });

    // Per the brief: 1s between samples, matching the tray's own "menu
    // open" cadence. The first sample is unavoidably slow (Sampler::new()
    // plus one measurement window), and the test harness budgets startup
    // time for that instead of forcing a faster steady-state cadence here.
    // The surplus samples a tighter cadence would produce are discarded
    // anyway: the cache thread below keeps only the newest one.
    let cadence = Arc::new(Cadence::new(1_000));
    let handle = spawn_sampler(Arc::clone(&cadence));
    let bg = Arc::clone(&cache);
    let cache_cadence = Arc::clone(&cadence);
    // The cache thread is event-driven: it blocks on the sampler
    // channel and wakes when a result lands, at the park deadline, or
    // never. It used to wake every 250ms to poll both the channel and
    // `last_request`, which made a parked, idle server cost a small
    // but non-zero slice of CPU forever (docs/budget.md) — the one
    // loop in the product that never parked. Now the only wakeups are
    // the samples themselves while someone is watching, one wake at
    // the park deadline after they stop, and none at all while parked:
    // the request loop unparks the sampler directly, and the sample
    // that produces is what wakes this thread.
    std::thread::spawn(move || loop {
        // Read `last_request` into a value first: a lock guard created
        // in the match scrutinee would live for the whole match,
        // holding the mutex across the blocking receive below and
        // deadlocking the request loop out of updating `last_request`
        // (and out of answering anything at all).
        let last_request = *bg.last_request.lock().unwrap();
        let outcome = match cache_wait(last_request, Instant::now()) {
            CacheWait::For(timeout) => handle.recv_timeout(timeout),
            CacheWait::Indefinite => {
                // Park the sampler when nobody has asked for
                // `PARK_AFTER_IDLE`: a closed tab should cost nothing,
                // which is the whole argument for this face. Both
                // `park()` and `unpark()` take a mutex and notify a
                // condvar unconditionally, so only call the one that
                // actually changes state.
                if !cache_cadence.is_parked() {
                    cache_cadence.park();
                }
                // Re-check after parking, because an accepted request
                // can land between the `cache_wait` above and the
                // `park()`: it updates `last_request` and then unparks
                // if parked, so either it ran before this re-check
                // (and the fresh `last_request` is seen here) or it
                // runs after (and sees the parked cadence and unparks
                // it itself). Without the re-check that interleaving
                // would park the sampler under a live dashboard until
                // its next poll happened to unpark it again.
                let last_request = *bg.last_request.lock().unwrap();
                if matches!(cache_wait(last_request, Instant::now()), CacheWait::For(_)) {
                    if cache_cadence.is_parked() {
                        cache_cadence.unpark();
                    }
                    continue;
                }
                handle.recv()
            }
        };

        // A sampler failure is recorded, not swallowed: the cached
        // snapshot stops being refreshed, `last_success` stops
        // advancing, and once it is `STALE_AFTER` old the endpoints
        // answer 503 with this error instead of serving the old
        // snapshot as if it were live. The snapshot itself is kept —
        // it becomes servable again the moment a sample succeeds.
        match outcome {
            Recv::Item(Ok(sample)) => {
                let snap = build_snapshot(SnapshotInputs {
                    metrics: &sample.metrics,
                    host: sample.host.clone(),
                    sample_ms: sample.sample_ms,
                    sampled_at: now_rfc3339(),
                    mem_pressure: mem_pressure_level(),
                    thermal_state: thermal_state(),
                    load_avg: load_avg(),
                    uptime_s: uptime_s(),
                });
                *bg.latest.lock().unwrap() = Some(snap);
                *bg.last_success.lock().unwrap() = Some(Instant::now());
                *bg.last_error.lock().unwrap() = None;
            }
            Recv::Item(Err(e)) => {
                *bg.last_error.lock().unwrap() = Some(e);
            }
            // The park deadline arrived with no sample. Loop and
            // re-read `last_request`: a request that landed during the
            // wait has moved the deadline, and only a genuinely idle
            // server falls through to parking above.
            Recv::Timeout => {}
            // The sampler thread is gone. Record it and stop: there
            // will never be another sample, so `last_success` stops
            // advancing and the snapshot goes stale into the 503 path
            // on its own. Looping instead would spin — a disconnected
            // channel answers every receive immediately — which is
            // the busy loop this thread exists to not be.
            Recv::Disconnected => {
                // Keep an error the worker already reported, if there
                // is one: its construction-failure path sends the
                // reason and then returns, so the disconnect that
                // follows immediately must not overwrite the reason
                // with the generic stop. A success would have cleared
                // `last_error`, so a value still standing here is
                // genuinely the last thing the worker said.
                let mut last_error = bg.last_error.lock().unwrap();
                if last_error.is_none() {
                    *last_error = Some(SAMPLER_STOPPED.to_string());
                }
                break;
            }
        }
    });

    let addr = format!("127.0.0.1:{port}");
    let server = Server::http(&addr).map_err(|e| format!("cannot bind {addr}: {e}"))?;
    println!("vitals serving http://{addr}");
    if open_browser {
        open_in_browser(&addr);
    }

    for request in server.incoming_requests() {
        // Refusals come before `last_request` is touched and before
        // the sampler is unparked: a rejected request must not count
        // as someone watching, or a page hammering this port would
        // also keep the background sampler awake forever.
        if !host_is_local(&request) {
            let _ = request.respond(
                Response::from_string(error_body("request rejected: non-local Host header"))
                    .with_header(json_header())
                    .with_status_code(403),
            );
            continue;
        }
        if !origin_is_local(&request) {
            let _ = request.respond(
                Response::from_string(error_body("request rejected: non-local Origin header"))
                    .with_header(json_header())
                    .with_status_code(403),
            );
            continue;
        }
        if !method_allowed(request.method()) {
            let _ = request.respond(
                Response::from_string(error_body("method not allowed: this server only reads"))
                    .with_header(json_header())
                    .with_header(Header::from_bytes(&b"Allow"[..], &b"GET"[..]).unwrap())
                    .with_status_code(405),
            );
            continue;
        }
        // Someone is watching: move the park deadline out and wake
        // the sampler directly, rather than leaving the cache thread
        // to notice on a poll. The order matters — `last_request`
        // first, then the unpark — because the cache thread parks and
        // then re-reads `last_request`; between the two orderings,
        // one side always sees the other (see the cache thread). Only
        // unpark when actually parked: `unpark()` notifies
        // unconditionally, and a dashboard polling every second must
        // not wake the sampler worker out of its between-samples wait
        // on every request.
        *cache.last_request.lock().unwrap() = Instant::now();
        if cadence.is_parked() {
            cadence.unpark();
        }
        let r = route(request.url());
        let response = match r {
            Route::Snapshot => match cache.fresh_snapshot() {
                Ok(s) => Response::from_string(serde_json::to_string(&s).unwrap())
                    .with_header(json_header()),
                Err(e) => Response::from_string(error_body(&e))
                    .with_header(json_header())
                    .with_status_code(503),
            },
            // Cached for `EXPENSIVE_TTL`: see `BodyCache`. The dashboard
            // polls every 5 s, so it always sees a fresh computation;
            // anything asking faster shares one.
            Route::Top => match cache.top.get_or_compute_at(Instant::now(), || {
                crate::cli::collect_top(10)
                    .and_then(|t| serde_json::to_string(&t).map_err(|e| e.to_string()))
            }) {
                Ok(body) => Response::from_string(body).with_header(json_header()),
                Err(e) => Response::from_string(error_body(&e))
                    .with_header(json_header())
                    .with_status_code(500),
            },
            // ReadOnly: this endpoint is polled every 5s by the dashboard. Writing
            // the baseline here would reset it on every poll and silently disable
            // swap-trend detection for every reader, the CLI included.
            // Reuse the cached snapshot the background sampler already took.
            // Calling the collecting variant here would stand up a second
            // `macmon::Sampler` on every poll and sample the SoC alongside
            // our own worker.
            Route::Pressure => match cache.fresh_snapshot() {
                Err(e) => Response::from_string(error_body(&e))
                    .with_header(json_header())
                    .with_status_code(503),
                Ok(snap) => {
                    match cache.pressure.get_or_compute_at(Instant::now(), || {
                        crate::cli::pressure_from_snapshot(snap, crate::cli::Baseline::ReadOnly)
                            .and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
                    }) {
                        Ok(body) => Response::from_string(body).with_header(json_header()),
                        Err(e) => Response::from_string(error_body(&e))
                            .with_header(json_header())
                            .with_status_code(500),
                    }
                }
            },
            Route::Version => Response::from_string(version_body()).with_header(json_header()),
            Route::Index => assets::index(),
            Route::Asset(p) => assets::serve(&p),
            // JSON, not the bare "not found" text this used to send: an agent
            // that mistypes an endpoint got a parse error instead of an answer.
            Route::NotFound => Response::from_string(error_body("not found"))
                .with_header(json_header())
                .with_status_code(404),
        };
        let _ = request.respond(response);
    }
    Ok(())
}

mod assets;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_body_escapes_quotes_and_backslashes_into_valid_json() {
        let body = error_body(r#"bad path: "..\weird""#);
        let v: serde_json::Value =
            serde_json::from_str(&body).expect("error body must be valid JSON");
        assert_eq!(v["error"], r#"bad path: "..\weird""#);
    }

    #[test]
    fn only_loopback_names_are_accepted() {
        // Left column is the Host header verbatim; right is whether the
        // request is served. The refusals are the rebinding shapes: a name
        // the attacker controls that merely contains, extends or prefixes a
        // loopback name. Each was checked against a running server.
        let cases = [
            // real local clients
            ("localhost", true),
            ("localhost:8830", true),
            ("LOCALHOST:8830", true),
            ("127.0.0.1", true),
            ("127.0.0.1:8830", true),
            ("[::1]", true),
            ("[::1]:8830", true),
            // a trailing dot is the same name, fully qualified
            ("localhost.", true),
            ("localhost.:9", true),
            // rebinding
            ("evil.com", false),
            ("evil.com:8830", false),
            ("localhost.evil.com", false),
            ("localhost.evil.com.", false),
            ("127.0.0.1.evil.com", false),
            ("xlocalhost", false),
            ("localhosts", false),
            // a bracketed literal must END at the bracket, or the tail is
            // the attacker's: reading to the first `]` admitted this one
            ("[::1].evil.com", false),
            ("[::1]x", false),
            ("[::1]:80x", false),
            ("[::1", false),
            // a colon that is not a port must not truncate the name
            ("localhost:evil", false),
            // IPv6 without brackets is malformed; no real client sends it
            ("::1", false),
        ];
        for (host, want) in cases {
            assert_eq!(
                host_is_loopback(Some(host)),
                want,
                "Host: {host:?} should {} be served",
                if want { "" } else { "not" }
            );
        }
        // HTTP/1.0 and hand-rolled clients send no Host at all.
        assert!(host_is_loopback(None));
    }

    #[test]
    fn only_loopback_origins_are_accepted() {
        // The dashboard is same-origin, so its Origin is the loopback
        // address it was served from. Everything else is a page on some
        // other site trying to make this server work — the `no-cors`
        // fetch that cannot read the answer but can still trigger the
        // process-table walk behind it.
        let cases = [
            // the dashboard itself, and other local pages
            ("http://127.0.0.1:9876", true),
            ("http://localhost:9876", true),
            ("http://LOCALHOST", true),
            ("https://[::1]:9876", true),
            ("http://localhost.", true),
            // other sites
            ("https://evil.com", false),
            ("http://evil.com:9876", false),
            ("http://localhost.evil.com", false),
            ("http://127.0.0.1.evil.com", false),
            // the opaque origin: sandboxed frames and file: pages
            ("null", false),
            // not shapes a browser sends as an Origin
            ("file://", false),
            ("http://127.0.0.1:9876/api/top", false),
            ("http://user@127.0.0.1:9876", false),
            ("127.0.0.1:9876", false),
            ("", false),
        ];
        for (origin, want) in cases {
            assert_eq!(
                origin_is_loopback(Some(origin)),
                want,
                "Origin: {origin:?} should {} be served",
                if want { "" } else { "not" }
            );
        }
        // curl and other local tools send no Origin at all.
        assert!(origin_is_loopback(None));
    }

    #[test]
    fn only_get_is_served() {
        assert!(method_allowed(&tiny_http::Method::Get));
        for method in [
            tiny_http::Method::Post,
            tiny_http::Method::Put,
            tiny_http::Method::Delete,
            tiny_http::Method::Head,
            tiny_http::Method::Options,
        ] {
            assert!(!method_allowed(&method), "{method:?} must be refused");
        }
    }

    #[test]
    fn an_expensive_body_is_computed_once_per_ttl_window() {
        let cache = BodyCache::new();
        let t0 = Instant::now();
        let calls = std::cell::Cell::new(0);
        // Captures only a `Cell`, so the closure is `Copy` and each call
        // below can hand it over by value.
        let compute = || {
            calls.set(calls.get() + 1);
            Ok::<String, String>(format!("body {}", calls.get()))
        };

        assert_eq!(cache.get_or_compute_at(t0, compute).unwrap(), "body 1");
        // Inside the window, however many requests arrive, the work is
        // not repeated — this is the cap on triggered process walks.
        for offset_ms in [0, 500, 1_999] {
            assert_eq!(
                cache
                    .get_or_compute_at(t0 + Duration::from_millis(offset_ms), compute)
                    .unwrap(),
                "body 1"
            );
        }
        assert_eq!(calls.get(), 1);

        // At the boundary the next request recomputes, once.
        assert_eq!(
            cache
                .get_or_compute_at(t0 + EXPENSIVE_TTL, compute)
                .unwrap(),
            "body 2"
        );
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn a_failed_computation_is_not_cached() {
        let cache = BodyCache::new();
        let t0 = Instant::now();
        let failed = cache.get_or_compute_at(t0, || Err::<String, String>("boom".into()));
        assert_eq!(failed.unwrap_err(), "boom");
        // The very next request retries instead of replaying the error
        // for the rest of the window.
        let retried = cache.get_or_compute_at(t0, || Ok::<String, String>("fine".into()));
        assert_eq!(retried.unwrap(), "fine");
    }

    #[test]
    fn a_snapshot_is_served_only_while_the_sampler_is_succeeding() {
        let t0 = Instant::now();
        // Nothing sampled yet: warming up, whatever the clock says.
        assert_eq!(
            freshness::<&str>(None, None, t0),
            Err(FreshnessError::WarmingUp)
        );
        // Fresh, and at the boundary: served.
        assert_eq!(freshness(Some("snap"), Some(t0), t0), Ok("snap"));
        assert_eq!(
            freshness(Some("snap"), Some(t0), t0 + STALE_AFTER),
            Ok("snap")
        );
        // Past the boundary the old snapshot is refused, with its age,
        // rather than served as if it described the machine now. This
        // is the sampler-failure case: successes stopped at t0.
        assert_eq!(
            freshness(
                Some("snap"),
                Some(t0),
                t0 + STALE_AFTER + Duration::from_secs(5)
            ),
            Err(FreshnessError::Stale(STALE_AFTER + Duration::from_secs(5)))
        );
        // A snapshot without a success time is not trustworthy either.
        assert_eq!(
            freshness(Some("snap"), None, t0),
            Err(FreshnessError::WarmingUp)
        );
    }

    #[test]
    fn the_cache_thread_waits_until_the_park_deadline_and_no_longer() {
        let t0 = Instant::now();
        // A request just landed: the whole idle window remains, and
        // the wait is that window — not a fixed poll interval. Samples
        // arriving meanwhile wake the thread early; this timeout only
        // bounds how long it can go without re-checking for a viewer.
        assert_eq!(cache_wait(t0, t0), CacheWait::For(PARK_AFTER_IDLE));
        assert_eq!(
            cache_wait(t0, t0 + Duration::from_secs(4)),
            CacheWait::For(Duration::from_secs(6))
        );
        // Just inside the deadline there is still a wait, however
        // short; parking early would cut off a viewer who is merely
        // between polls.
        assert_eq!(
            cache_wait(t0, t0 + PARK_AFTER_IDLE - Duration::from_millis(1)),
            CacheWait::For(Duration::from_millis(1))
        );
        // At the deadline, and past it, the wait is indefinite: the
        // sampler parks and only the next accepted request's unpark —
        // via the sample it produces — wakes the thread again.
        assert_eq!(cache_wait(t0, t0 + PARK_AFTER_IDLE), CacheWait::Indefinite);
        assert_eq!(
            cache_wait(t0, t0 + PARK_AFTER_IDLE + Duration::from_secs(60)),
            CacheWait::Indefinite
        );
    }

    #[test]
    fn a_request_during_the_wait_moves_the_park_deadline_out() {
        let t0 = Instant::now();
        // The thread went to sleep at t0 with a deadline of t0 + 10s.
        // A request lands at t0 + 9s; it does not wake the cache
        // thread (the sampler is already awake, and its next sample
        // does that), so the thread's timeout still fires at the old
        // deadline — where re-reading `last_request` must produce a
        // fresh wait, not a park under the live dashboard.
        assert_eq!(
            cache_wait(t0, t0 + Duration::from_secs(9)),
            CacheWait::For(Duration::from_secs(1))
        );
        let last_request = t0 + Duration::from_secs(9);
        assert_eq!(
            cache_wait(last_request, t0 + PARK_AFTER_IDLE),
            CacheWait::For(Duration::from_secs(9))
        );
    }

    /// Answer one connection with `reply`, then stop. Returns the address.
    fn one_shot_listener(reply: &'static [u8]) -> std::net::SocketAddr {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            if let Ok((mut c, _)) = l.accept() {
                let mut scratch = [0u8; 1024];
                let _ = c.read(&mut scratch);
                let _ = c.write_all(reply);
            }
        });
        addr
    }

    /// A port that is reserved but has no listener: bound, never
    /// `listen()`ed, held until dropped. Nothing else can be handed it, and
    /// a connect to it is refused, which is exactly what "free" means to
    /// `probe`. `libc` because std has no bind-without-listen.
    ///
    /// The obvious way to get a free port, `TcpListener::bind(":0")` then
    /// drop, is a *listening* socket, and on GitHub's macOS runner a connect
    /// made right after closing one can still complete the handshake before
    /// the kernel has finished tearing the listener down: the request is
    /// written, the read returns nothing, and `probe` reports a stranger.
    /// Measured on that runner at 1 in 20 and then 6 in 30 loaded runs of
    /// this test binary, and never once on a real Mac. A socket that never
    /// listened has no handshake to finish, so it cannot do that.
    struct ReservedPort {
        fd: libc::c_int,
        port: u16,
    }

    impl ReservedPort {
        fn new() -> Self {
            // SAFETY: socket/bind/getsockname on a descriptor this struct
            // owns and closes in `Drop`; the sockaddr buffers are zeroed and
            // sized here, and every call's return is checked.
            unsafe {
                let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
                assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
                let mut sa: libc::sockaddr_in = std::mem::zeroed();
                sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
                sa.sin_family = libc::AF_INET as libc::sa_family_t;
                sa.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
                let len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
                let sa_ptr = (&sa as *const libc::sockaddr_in).cast::<libc::sockaddr>();
                assert_eq!(
                    libc::bind(fd, sa_ptr, len),
                    0,
                    "bind: {}",
                    std::io::Error::last_os_error()
                );
                let mut got: libc::sockaddr_in = std::mem::zeroed();
                let mut got_len = len;
                let got_ptr = (&mut got as *mut libc::sockaddr_in).cast::<libc::sockaddr>();
                assert_eq!(
                    libc::getsockname(fd, got_ptr, &mut got_len),
                    0,
                    "getsockname: {}",
                    std::io::Error::last_os_error()
                );
                Self {
                    fd,
                    port: u16::from_be(got.sin_port),
                }
            }
        }

        fn addr(&self) -> std::net::SocketAddr {
            std::net::SocketAddr::from(([127, 0, 0, 1], self.port))
        }
    }

    impl Drop for ReservedPort {
        fn drop(&mut self) {
            // SAFETY: `fd` is a descriptor this struct opened and nothing
            // else closes.
            unsafe { libc::close(self.fd) };
        }
    }

    #[test]
    fn an_unheld_port_probes_as_free() {
        let reserved = ReservedPort::new();
        assert_eq!(
            probe(&reserved.addr()),
            Probe::Free,
            "port {}",
            reserved.port
        );
    }

    #[test]
    fn a_listener_that_answers_like_vitals_is_recognised() {
        let addr = one_shot_listener(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"schema_version\":1}",
        );
        assert_eq!(probe(&addr), Probe::Vitals);
    }

    #[test]
    fn some_other_service_on_the_port_is_not_mistaken_for_vitals() {
        // The whole point: a successful connect is not an identification.
        // Pointing a browser at this would hand an unrelated local service
        // the URL the user trusts as their dashboard.
        let addr = one_shot_listener(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
        assert_eq!(probe(&addr), Probe::Stranger);
    }

    #[test]
    fn ensure_running_starts_a_server_and_returns_fast() {
        // The tray calls this on the AppKit main thread, so how long it
        // blocks is a UI property, not just a performance one: anything
        // approaching a frame budget shows up as the menu stuttering shut.
        // Reserved without ever listening, then released: see `ReservedPort`
        // for why a dropped `TcpListener` is not a free port here.
        let port = ReservedPort::new().port;

        let started = std::time::Instant::now();
        let addr = ensure_running(port).expect("a free port must yield a server");
        let took = started.elapsed();
        assert_eq!(addr, format!("127.0.0.1:{port}"));

        // Measured at ~4ms; 100ms is loose enough not to flake on a loaded
        // machine and tight enough to catch the readiness loop regressing
        // back into a coarse sleep.
        assert!(
            took < std::time::Duration::from_millis(100),
            "ensure_running blocked the main thread for {took:?}"
        );

        // Idempotent: a second call finds the server already up and must not
        // start another or fail on the bind.
        let again = ensure_running(port).expect("second call must reuse the running server");
        assert_eq!(again, addr);
    }

    #[test]
    fn ensure_running_refuses_a_port_held_by_something_else() {
        // The failure the user can actually hit, and the one that has to
        // produce a message rather than a silent no-op.
        let addr = one_shot_listener(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
        let err = ensure_running(addr.port()).expect_err("a stranger must not be served");
        assert!(
            err.contains("already in use"),
            "the message must say what is wrong: {err}"
        );
    }

    #[test]
    fn a_listener_that_accepts_and_says_nothing_is_not_vitals() {
        // Silence must resolve to Stranger, not hang and not pass. The read
        // timeout is what bounds this.
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        let started = std::time::Instant::now();
        assert_eq!(probe(&addr), Probe::Stranger);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "probe must not block on a silent listener"
        );
        drop(l);
    }
}
