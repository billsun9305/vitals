//! Ownership of `macmon::Sampler`.
//!
//! `Sampler` is `!Send` and `!Sync`, so it can never be constructed on one
//! thread and moved to another. Every consumer either calls `sample_once`
//! (build, sample, drop) or builds a `SamplerSession` on the thread that
//! will drive it. `Sample` is deliberately plain data so it *can* cross a
//! channel to the AppKit main thread.

use crate::host::{host_from_soc, ncpu};
use crate::schema::Host;
use macmon::{Metrics, Sampler};

/// One completed sampling window, safe to send between threads.
#[derive(Debug)]
pub struct Sample {
    pub metrics: Metrics,
    pub host: Host,
    pub sample_ms: u32,
}

/// A live `Sampler` plus the static host description, so repeated sampling
/// pays the construction cost once.
pub struct SamplerSession {
    sampler: Sampler,
    host: Host,
}

impl SamplerSession {
    pub fn new() -> Result<Self, String> {
        // `Box<dyn Error>` is not `Send`; stringify before it can escape.
        let sampler = Sampler::new().map_err(|e| format!("Sampler::new failed: {e}"))?;
        let host = host_from_soc(sampler.get_soc_info(), ncpu());
        Ok(Self { sampler, host })
    }

    /// Block for `interval_ms` and return the deltas measured across it.
    pub fn next(&mut self, interval_ms: u32) -> Result<Sample, String> {
        let metrics = self
            .sampler
            .get_metrics(interval_ms)
            .map_err(|e| format!("get_metrics failed: {e}"))?;
        Ok(Sample {
            metrics,
            host: self.host.clone(),
            sample_ms: interval_ms,
        })
    }
}

/// Build a sampler, take one window, drop it. The CLI's whole sampling path.
pub fn sample_once(interval_ms: u32) -> Result<Sample, String> {
    SamplerSession::new()?.next(interval_ms)
}

/// Whether this Mac exposes the IOReport channels the sampler reads.
///
/// Every Apple Silicon Mac does. A virtual machine running on one — GitHub's
/// macOS runners among them — does not: IOReport exists there, but the CPU
/// frequency channels are missing, and `macmon::Sampler::new` fails with
/// "No CPU frequencies found". Nothing that samples can work in that case,
/// so tests that need real samples call [`skip_without_hardware!`] and
/// return, leaving the pure tests to carry the suite on the runner.
///
/// Probed once per process and cached: `Sampler::new` costs about half a
/// second, and every test binary would otherwise pay it per test.
pub fn hardware_probe() -> Result<(), String> {
    static PROBE: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    PROBE
        .get_or_init(|| SamplerSession::new().map(|_| ()))
        .clone()
}

/// Whether a sampler error means the machine has no IOReport CPU channels
/// (a virtual machine), as opposed to a bug. Only this case is a reason to
/// skip a test; anything else should fail loudly.
pub fn is_missing_channels(err: &str) -> bool {
    err.contains("No CPU frequencies found")
}

/// Return early from a test that needs real hardware when there is none —
/// see [`hardware_probe`]. Prints why, so the run's output shows what was
/// skipped instead of silently passing. Any other sampler failure panics
/// with its message, because that is a bug, not an environment.
#[macro_export]
macro_rules! skip_without_hardware {
    () => {
        match $crate::sample::hardware_probe() {
            Ok(()) => {}
            Err(reason) if $crate::sample::is_missing_channels(&reason) => {
                eprintln!("skipped: {reason} (no IOReport CPU channels; a virtual machine?)");
                return;
            }
            Err(reason) => panic!("sampler failed: {reason}"),
        }
    };
}

use crate::cadence::Cadence;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

/// The error reported once the sampler worker thread is gone and every
/// result it managed to queue has been delivered. It is the only error
/// that never clears: there is no worker left to produce a later success.
pub const SAMPLER_STOPPED: &str = "sampler thread stopped";

/// The outcome of a blocking receive on a [`SamplerHandle`].
///
/// Disconnection is its own variant rather than an `Err` item so a
/// blocking consumer can tell "the worker reported a failure and is
/// still looping" (keep waiting) from "the worker is gone" (stop
/// waiting — another receive would return at once, forever, and a
/// consumer that looped on it would spin). [`SamplerHandle::try_recv`]
/// keeps reporting disconnection as `Err(SAMPLER_STOPPED)`, which is
/// the shape its existing caller latches on.
#[derive(Debug, PartialEq, Eq)]
pub enum Recv<T> {
    /// A result from the worker, drained to the newest queued success
    /// exactly as [`SamplerHandle::try_recv`] drains.
    Item(Result<T, String>),
    /// Nothing arrived within the timeout. Only
    /// [`SamplerHandle::recv_timeout`] returns this.
    Timeout,
    /// The worker thread is gone and its queue is empty.
    Disconnected,
}

/// The receiving end of the sampler worker.
pub struct SamplerHandle {
    rx: Receiver<Result<Sample, String>>,
    pub cadence: Arc<Cadence>,
}

impl SamplerHandle {
    /// Non-blocking. Returns the **newest** sample, discarding any older ones
    /// still queued; `None` when nothing new has arrived. The AppKit main
    /// thread must never block on this.
    ///
    /// The channel is unbounded, so returning its front element would make
    /// the tray display data that falls further and further behind whenever
    /// the main thread polls slower than the worker samples — under timer
    /// coalescing, a modal run loop, or just a 1s timer racing the 1s
    /// menu-open cadence. A display wants the latest value, never a backlog,
    /// so drain to it. An error is returned as soon as it is seen rather than
    /// being discarded by a later success.
    pub fn try_recv(&self) -> Option<Result<Sample, String>> {
        try_recv_from(&self.rx)
    }

    /// Block until the worker produces a result or goes away.
    ///
    /// For threads that can afford to block — the server's cache thread,
    /// which has nothing to do between samples — this replaces polling
    /// the channel on a timer: the thread wakes when a sample actually
    /// lands, and not before. Never call it from the AppKit main thread;
    /// that is what [`SamplerHandle::try_recv`] is for.
    ///
    /// Drain semantics match `try_recv`: once the first result arrives,
    /// anything already queued behind it is drained to the newest
    /// success, and an error is returned as soon as it is seen rather
    /// than being discarded by a later success (the success stays
    /// queued for the next call). Buffered results are delivered before
    /// disconnection is reported, so a worker that queued a final
    /// sample — or a final error — and then died has that result read
    /// first, and only the following call returns
    /// [`Recv::Disconnected`].
    pub fn recv(&self) -> Recv<Sample> {
        recv_from(&self.rx)
    }

    /// Block for at most `timeout` for the worker's next result.
    ///
    /// [`Recv::Timeout`] means nothing arrived in the window; the
    /// handle is unaffected and the next call waits afresh. A zero
    /// timeout is a non-blocking check that still distinguishes
    /// [`Recv::Disconnected`] from an empty queue, unlike `try_recv`.
    /// Drain and disconnection semantics match [`SamplerHandle::recv`].
    pub fn recv_timeout(&self, timeout: Duration) -> Recv<Sample> {
        recv_timeout_from(&self.rx, timeout)
    }
}

/// Drain everything already queued behind `first`, keeping only the
/// newest success.
///
/// An error short-circuits: it is returned as soon as it is seen, the
/// successes queued before it are discarded, and anything queued after
/// it stays for the next receive. That is the one ordering rule every
/// receive path shares — an error must never be swallowed by a later
/// success, because the consumer's "sampling is failing" state is set
/// from it. Disconnection mid-drain likewise just ends the drain: the
/// buffered success is delivered now and the stop is reported by the
/// next receive, when the queue is empty.
fn drain_to_newest<T>(
    rx: &Receiver<Result<T, String>>,
    first: Result<T, String>,
) -> Result<T, String> {
    let mut newest = first?;
    loop {
        match rx.try_recv() {
            Ok(Ok(value)) => newest = value,
            Ok(Err(e)) => return Err(e),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => return Ok(newest),
        }
    }
}

/// [`SamplerHandle::try_recv`] over any payload, so the drain and
/// disconnection rules are testable without fabricating a [`Sample`]
/// (which needs real IOReport metrics).
fn try_recv_from<T>(rx: &Receiver<Result<T, String>>) -> Option<Result<T, String>> {
    match rx.try_recv() {
        Ok(first) => Some(drain_to_newest(rx, first)),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(SAMPLER_STOPPED.to_string())),
    }
}

/// [`SamplerHandle::recv`] over any payload; see [`try_recv_from`].
fn recv_from<T>(rx: &Receiver<Result<T, String>>) -> Recv<T> {
    match rx.recv() {
        Ok(first) => Recv::Item(drain_to_newest(rx, first)),
        Err(_) => Recv::Disconnected,
    }
}

/// [`SamplerHandle::recv_timeout`] over any payload; see [`try_recv_from`].
fn recv_timeout_from<T>(rx: &Receiver<Result<T, String>>, timeout: Duration) -> Recv<T> {
    match rx.recv_timeout(timeout) {
        Ok(first) => Recv::Item(drain_to_newest(rx, first)),
        Err(RecvTimeoutError::Timeout) => Recv::Timeout,
        Err(RecvTimeoutError::Disconnected) => Recv::Disconnected,
    }
}

/// Start the sampler worker.
///
/// The `SamplerSession` is built *inside* the closure: `macmon::Sampler` is
/// `!Send`, so it cannot be constructed here and moved. `Sample` is plain
/// data and crosses the channel freely.
pub fn spawn_sampler(cadence: Arc<Cadence>) -> SamplerHandle {
    let (tx, rx) = mpsc::channel();
    let worker_cadence = Arc::clone(&cadence);

    std::thread::Builder::new()
        .name("vitals-sampler".to_string())
        .spawn(move || {
            let mut session = match SamplerSession::new() {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            loop {
                // Park rather than spin: zero wakeups while the display sleeps.
                worker_cadence.wait_while_parked();
                let interval = worker_cadence.interval_ms();
                // Measure over a short window, then wait out the rest of the
                // interval interruptibly. get_metrics blocks for exactly the
                // window it is given, so sampling for the full interval would
                // pin the worker inside a 30s call on low power and make an
                // open menu wait that long to take effect.
                let window = interval.min(crate::cadence::SAMPLE_WINDOW_MS);
                let tick = std::time::Instant::now();
                match session.next(window) {
                    Ok(sample) => {
                        if tx.send(Ok(sample)).is_err() {
                            return; // main thread went away
                        }
                    }
                    Err(e) => {
                        if tx.send(Err(e)).is_err() {
                            return;
                        }
                    }
                }
                // Sleep the rest of the *measured* iteration, not
                // `interval - window`. get_metrics measures from the last
                // sample point rather than blocking afresh, so once a gap
                // has already elapsed it returns in ~12ms — and subtracting
                // a window that was never spent made every period come out
                // a full window short (a 5s cadence ticking every 4s).
                let spent = tick.elapsed().as_millis().min(u32::MAX as u128) as u32;
                worker_cadence.wait_between_samples(interval.saturating_sub(spent), interval);
            }
        })
        .expect("failed to spawn vitals-sampler thread");

    SamplerHandle { rx, cadence }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_missing_channels_error_is_an_environment_not_a_bug() {
        assert!(is_missing_channels(
            "Sampler::new failed: No CPU frequencies found"
        ));
        assert!(!is_missing_channels(
            "Sampler::new failed: IOReport: permission denied"
        ));
        assert!(!is_missing_channels(""));
    }

    // The blocking receives are exercised over a plain `i32` payload:
    // the drain/disconnect rules are the behaviour under test, and a
    // real `Sample` cannot be fabricated without IOReport metrics.
    // None of these need hardware, so they run on the CI runner too.

    #[test]
    fn a_blocking_recv_waits_for_the_worker_instead_of_polling() {
        let (tx, rx) = mpsc::channel::<Result<i32, String>>();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            let _ = tx.send(Ok(7));
        });
        let started = std::time::Instant::now();
        assert_eq!(recv_from(&rx), Recv::Item(Ok(7)));
        // It returned the value, and only once the value existed: the
        // wait is the point. A poll in disguise would still pass the
        // equality, so pin that the call actually blocked.
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(50),
            "recv returned before the sample was sent"
        );
        sender.join().expect("sender thread");
    }

    #[test]
    fn recv_timeout_reports_timeout_and_leaves_the_channel_usable() {
        let (tx, rx) = mpsc::channel::<Result<i32, String>>();
        let started = std::time::Instant::now();
        assert_eq!(
            recv_timeout_from(&rx, std::time::Duration::from_millis(60)),
            Recv::Timeout
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(50),
            "recv_timeout gave up before its timeout"
        );
        // A timeout is not a state change: the next result is still
        // delivered to the next call.
        tx.send(Ok(1)).expect("send after timeout");
        assert_eq!(recv_from(&rx), Recv::Item(Ok(1)));
        // A zero timeout checks without waiting.
        assert_eq!(
            recv_timeout_from(&rx, std::time::Duration::ZERO),
            Recv::Timeout
        );
    }

    #[test]
    fn a_blocking_recv_drains_to_the_newest_queued_success() {
        let (tx, rx) = mpsc::channel::<Result<i32, String>>();
        for value in [1, 2, 3] {
            tx.send(Ok(value)).expect("queue a success");
        }
        // Only the newest survives, exactly as `try_recv` has always
        // behaved: a consumer that fell behind wants the latest value,
        // never a backlog of stale ones.
        assert_eq!(recv_from(&rx), Recv::Item(Ok(3)));
        assert_eq!(try_recv_from(&rx), None);
    }

    #[test]
    fn an_error_is_not_swallowed_by_a_later_success() {
        let (tx, rx) = mpsc::channel::<Result<i32, String>>();
        tx.send(Ok(1)).expect("queue a success");
        tx.send(Err("boom".to_string())).expect("queue an error");
        tx.send(Ok(2)).expect("queue a later success");
        // The error is returned as soon as the drain reaches it; the
        // success before it is discarded with the rest of the backlog.
        assert_eq!(recv_from(&rx), Recv::Item(Err("boom".to_string())));
        // The success after it was not consumed by that drain: it is
        // what clears the consumer's error state on the next call.
        assert_eq!(recv_from(&rx), Recv::Item(Ok(2)));
    }

    #[test]
    fn disconnection_is_reported_only_once_the_queue_is_empty() {
        let (tx, rx) = mpsc::channel::<Result<i32, String>>();
        tx.send(Ok(1)).expect("queue a success");
        tx.send(Ok(2)).expect("queue a newer success");
        drop(tx);
        // Buffered results come first, drained to the newest...
        assert_eq!(recv_from(&rx), Recv::Item(Ok(2)));
        // ...and only then the stop, on both blocking paths. A
        // consumer that stops on `Disconnected` therefore never spins
        // on a dead channel, and never loses the final sample either.
        assert_eq!(recv_from(&rx), Recv::Disconnected);
        assert_eq!(
            recv_timeout_from(&rx, std::time::Duration::from_secs(5)),
            Recv::Disconnected,
            "a disconnected channel must not wait out the timeout"
        );
    }

    #[test]
    fn a_final_error_is_delivered_before_the_disconnection() {
        // The worker's construction-failure path sends one error and
        // then returns, so this is the exact shape a consumer sees
        // when sampling can never start: the reason first, the stop
        // second.
        let (tx, rx) = mpsc::channel::<Result<i32, String>>();
        tx.send(Err("Sampler::new failed: boom".to_string()))
            .expect("queue the final error");
        drop(tx);
        assert_eq!(
            recv_from(&rx),
            Recv::Item(Err("Sampler::new failed: boom".to_string()))
        );
        assert_eq!(recv_from(&rx), Recv::Disconnected);
    }

    #[test]
    fn try_recv_still_reports_a_dead_worker_as_the_stopped_error() {
        // The tray latches on this exact string to retire its poll
        // timer; the blocking paths distinguishing disconnection must
        // not change what the non-blocking one returns.
        let (tx, rx) = mpsc::channel::<Result<i32, String>>();
        tx.send(Ok(1)).expect("queue a success");
        drop(tx);
        assert_eq!(try_recv_from(&rx), Some(Ok(1)));
        assert_eq!(try_recv_from(&rx), Some(Err(SAMPLER_STOPPED.to_string())));
        // And it keeps reporting it, call after call.
        assert_eq!(try_recv_from(&rx), Some(Err(SAMPLER_STOPPED.to_string())));
    }

    #[test]
    fn sample_once_returns_a_plausible_sample() {
        crate::skip_without_hardware!();
        let s = sample_once(150).expect("sampling failed");
        assert_eq!(s.sample_ms, 150);
        assert!(
            s.metrics.memory.ram_total > 0,
            "ram_total should be non-zero"
        );
        assert!(!s.host.chip.is_empty());
        assert!(
            (0.0..=1.01).contains(&s.metrics.cpu_active_ratio),
            "active ratio out of range: {}",
            s.metrics.cpu_active_ratio
        );
    }

    #[test]
    fn a_session_can_be_reused_without_rebuilding_the_sampler() {
        crate::skip_without_hardware!();
        let mut session = SamplerSession::new().expect("Sampler::new failed");
        let a = session.next(100).expect("first sample failed");
        let b = session.next(100).expect("second sample failed");
        assert!(a.metrics.memory.ram_total > 0 && b.metrics.memory.ram_total > 0);
    }

    #[test]
    fn sample_is_send_so_it_can_cross_a_channel() {
        fn assert_send<T: Send>() {}
        assert_send::<Sample>();
    }

    #[test]
    fn the_requested_interval_actually_gates_the_sample_window() {
        crate::skip_without_hardware!();
        // Sample.sample_ms is a straight echo of the caller's argument, so
        // asserting on it proves only that the number survived the round
        // trip — a sampler that ignored interval_ms entirely and used a
        // fixed window would pass that check. Time it instead.
        use std::time::Instant;
        let mut s = SamplerSession::new().expect("Sampler::new() failed");
        let _ = s.next(100); // first call primes IOReport; don't time it

        let t = Instant::now();
        s.next(500).expect("long sample failed");
        let long = t.elapsed();

        let t = Instant::now();
        s.next(50).expect("short sample failed");
        let short = t.elapsed();

        // Generous bounds: this must not flake on a loaded machine. The
        // load-bearing claim is the lower bound on `long` — the sampler
        // cannot return early, so a hardcoded short window fails here.
        assert!(long.as_millis() >= 450, "500ms sample took only {long:?}");
        assert!(short.as_millis() < 300, "50ms sample took {short:?}");
    }

    /// Helper: poll for a sample, returning how long it took to arrive.
    #[cfg(test)]
    fn wait_for_sample(
        h: &SamplerHandle,
        budget: std::time::Duration,
    ) -> Option<std::time::Duration> {
        let t = std::time::Instant::now();
        while t.elapsed() < budget {
            if h.try_recv().is_some() {
                return Some(t.elapsed());
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        None
    }

    /// One worker exercises every cadence property in sequence.
    ///
    /// Deliberately a single test rather than several: each spawned worker
    /// builds its own `macmon::Sampler`, and two of them sampling IOReport
    /// concurrently under a loaded test run is flaky. One worker, staged
    /// assertions.
    #[test]
    fn the_worker_delivers_samples_responds_to_cadence_and_parks() {
        crate::skip_without_hardware!();
        use crate::cadence::TrayState;
        use std::time::Duration;

        // A slow cadence: one short measurement window, then a ~9s gap.
        let cadence = Arc::new(Cadence::new(10_000));
        let handle = super::spawn_sampler(Arc::clone(&cadence));
        assert!(
            wait_for_sample(&handle, Duration::from_secs(6)).is_some(),
            "no sample ever crossed the channel"
        );

        // 1. Speeding up the cadence must not wait out the old interval.
        cadence.set_state(TrayState {
            menu_open: true,
            on_battery: true,
            low_power: true,
            display_asleep: false,
        });
        let took = wait_for_sample(&handle, Duration::from_secs(8))
            .expect("no sample after the cadence was sped up");
        assert!(
            took < Duration::from_secs(4),
            "cadence change took {took:?}; the worker waited out the old interval"
        );

        // 2. Parking must actually stop the worker, not merely flip a flag.
        // The flag round-trip alone is covered by cadence's own tests;
        // asserting only that here would leave the suite with no coverage of
        // the behaviour that matters.
        // park() cannot abort a measurement already inside its window — it
        // only stops the next one — so wait out a full window before
        // draining, or the in-flight sample lands after the drain and looks
        // like the worker ignored the park.
        cadence.park();
        std::thread::sleep(Duration::from_millis(
            (crate::cadence::SAMPLE_WINDOW_MS + 800) as u64,
        ));
        while handle.try_recv().is_some() {} // drain whatever was in flight
        std::thread::sleep(Duration::from_millis(
            (crate::cadence::SAMPLE_WINDOW_MS + 800) as u64,
        ));
        assert!(
            handle.try_recv().is_none(),
            "worker kept sampling after park"
        );

        // 3. ...and unparking must wake it again. This is the only coverage
        // in the suite of the notify path where a lost wakeup would live.
        cadence.unpark();
        assert!(
            wait_for_sample(&handle, Duration::from_secs(6)).is_some(),
            "worker never resumed after unpark — lost wakeup"
        );
        cadence.park();
    }
}
