//! One prior observation, for trend detection in `pressure`.
//!
//! Deliberately not a ring buffer: a ring shared by concurrent CLI
//! invocations needs locking, and the only trend `vitals` reports is a delta
//! against a single earlier point. One atomically-replaced file has no
//! locking, no partial-write window, and no stale-index failure mode.
//!
//! Only one-shot invocations write this file: `vitals pressure` from the
//! command line. The tray never does, and neither does `/api/pressure` —
//! see `Baseline::ReadOnly` in the app crate. A continuously-polling face
//! that stored a baseline would reset it faster than any trend could
//! accumulate, disabling swap-growth detection for every reader rather than
//! just itself. Writing here is a claim about when the last *question* was
//! asked, not about when the process last sampled.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Older than this and the observation is not usable as a trend baseline.
pub const MAX_AGE_S: u64 = 900;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Observation {
    pub schema_version: u32,
    pub unix_s: u64,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub swap_used_mb: u64,
}

pub fn unix_now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `$XDG_CACHE_HOME/vitals/last.json`, else `~/.cache/vitals/last.json`.
pub fn path() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("vitals").join("last.json")
}

/// Load the stored observation, or `None` if it is absent, unreadable,
/// corrupt, from a different schema, stale, or in the future.
pub fn load_from(p: &Path, now_s: u64) -> Option<Observation> {
    let bytes = std::fs::read(p).ok()?;
    let obs: Observation = serde_json::from_slice(&bytes).ok()?;
    if obs.schema_version != crate::schema::SCHEMA_VERSION {
        return None;
    }
    if obs.unix_s > now_s {
        return None; // clock moved backwards
    }
    if now_s - obs.unix_s > MAX_AGE_S {
        return None;
    }
    Some(obs)
}

/// A sibling temp path no other writer will pick.
///
/// The name carries the pid, a per-process sequence number and a
/// nanosecond stamp, and `store_to` additionally opens it with
/// `create_new`, retrying on collision — so uniqueness does not rest
/// on any one of those being unrepeatable. The old fixed
/// `last.json.tmp` was shared by every concurrent `vitals pressure`:
/// two writers interleaved into one file, and whichever renamed second
/// either published the other's half-written bytes or failed outright
/// because the first rename had already taken the file away.
fn sibling_tmp_path(p: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "last.json".to_string());
    let tmp_name = format!("{name}.{}.{seq}.{nanos}.tmp", std::process::id());
    match p.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Write via a unique sibling temp file and `rename`, so a reader never
/// sees a half-written document and concurrent writers never share —
/// or rename away — each other's temp file. The rename is still the
/// only publication step, so the last writer to finish wins whole.
pub fn store_to(p: &Path, obs: &Observation) -> std::io::Result<()> {
    if let Some(dir) = p.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let bytes = serde_json::to_vec(obs)?;
    // Bounded retries: a collision means the name was taken (a stale
    // temp from a crashed writer with a recycled pid, say), and the
    // next sequence number is a fresh name. Giving up after a few
    // tries beats spinning if something is systematically in the way.
    let mut last_err = None;
    for _ in 0..16 {
        let tmp = sibling_tmp_path(p);
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        let written = file.write_all(&bytes).and_then(|()| file.flush());
        drop(file);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        return match std::fs::rename(&tmp, p) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                Err(e)
            }
        };
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique history temp file",
        )
    }))
}

pub fn load(now_s: u64) -> Option<Observation> {
    load_from(&path(), now_s)
}

pub fn store(obs: &Observation) -> std::io::Result<()> {
    store_to(&path(), obs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("vitals-test-{}-{}.json", std::process::id(), tag))
    }

    fn obs(unix_s: u64, swap: u64) -> Observation {
        Observation {
            schema_version: 1,
            unix_s,
            mem_used_mb: 1000,
            mem_total_mb: 36864,
            swap_used_mb: swap,
        }
    }

    #[test]
    fn round_trips_through_the_file() {
        let p = temp_path("roundtrip");
        let _ = std::fs::remove_file(&p);
        store_to(&p, &obs(1_000_000, 512)).unwrap();
        let got = load_from(&p, 1_000_010).expect("should load");
        assert_eq!(got.swap_used_mb, 512);
        assert_eq!(got.unix_s, 1_000_000);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn missing_file_is_none_not_an_error() {
        assert!(load_from(&temp_path("absent"), 1_000_000).is_none());
    }

    #[test]
    fn stale_observations_are_rejected() {
        let p = temp_path("stale");
        store_to(&p, &obs(1_000_000, 512)).unwrap();
        assert!(load_from(&p, 1_000_000 + MAX_AGE_S + 1).is_none());
        assert!(load_from(&p, 1_000_000 + MAX_AGE_S - 1).is_some());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn future_timestamps_are_rejected() {
        // A clock change must not produce a negative elapsed time.
        let p = temp_path("future");
        store_to(&p, &obs(2_000_000, 512)).unwrap();
        assert!(load_from(&p, 1_000_000).is_none());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn mismatched_schema_version_is_rejected() {
        let p = temp_path("schema-mismatch");
        let mut bad = obs(1_000_000, 512);
        bad.schema_version = 999;
        store_to(&p, &bad).unwrap();
        assert!(load_from(&p, 1_000_010).is_none());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn corrupt_files_are_ignored() {
        let p = temp_path("corrupt");
        std::fs::write(&p, b"{ not json").unwrap();
        assert!(load_from(&p, 1_000_000).is_none());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn store_replaces_atomically_leaving_no_tmp_file() {
        // Own directory, so the no-leftover scan below cannot see
        // another test's temp files.
        let dir =
            std::env::temp_dir().join(format!("vitals-test-{}-atomic-dir", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("last.json");
        store_to(&p, &obs(1_000_000, 1)).unwrap();
        store_to(&p, &obs(1_000_001, 2)).unwrap();
        assert_eq!(load_from(&p, 1_000_002).unwrap().swap_used_mb, 2);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sibling_tmp_paths_are_unique_per_call() {
        let p = temp_path("unique");
        let a = sibling_tmp_path(&p);
        let b = sibling_tmp_path(&p);
        assert_ne!(a, b);
        assert_eq!(
            a.parent(),
            p.parent(),
            "temp must stay a sibling for rename"
        );
        assert!(
            a.file_name()
                .unwrap()
                .to_string_lossy()
                .contains(&std::process::id().to_string()),
            "temp name should carry the pid: {a:?}"
        );
    }

    #[test]
    fn concurrent_stores_never_clobber_each_other() {
        // The shared-temp race: many writers, one destination. Every
        // store must succeed (nobody's temp is renamed out from under
        // them), the published file must be one writer's whole
        // observation, and no temp files may survive.
        let dir =
            std::env::temp_dir().join(format!("vitals-test-{}-concurrent-dir", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("last.json");
        let writers: Vec<_> = (0..16u64)
            .map(|i| {
                let p = p.clone();
                std::thread::spawn(move || store_to(&p, &obs(1_000_000, i)))
            })
            .collect();
        for w in writers {
            w.join().unwrap().expect("concurrent store should succeed");
        }
        let got = load_from(&p, 1_000_010).expect("published file should parse whole");
        assert!(got.swap_used_mb < 16, "got a torn observation: {got:?}");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["last.json".to_string()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
