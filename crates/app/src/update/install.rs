//! Staging, downloading, verifying and unpacking an update, and swapping
//! it into place. Everything here runs on the installer's worker thread;
//! nothing touches AppKit.
//!
//! The order is the design's: stage next to the bundle (same volume, so
//! the final swap is a rename), download `SHA256SUMS` then the tarball,
//! check the hash, unpack, check the version inside, check the signature,
//! spawn the relaunch helper, swap. The first failure stops the run and
//! `Staged`'s `Drop` removes the staging directory, so the installed bundle
//! is untouched by anything but a successful `swap_into`.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{
    NSFileManager, NSFileManagerItemReplacementOptions, NSMutableDictionary, NSSearchPathDirectory,
    NSSearchPathDomainMask, NSString, NSURL,
};
use sha2::{Digest, Sha256};

use super::codesign;
use super::http;
use super::release::{expected_sum, Release, Source, UpdateError, Version};

/// The tarball's one top-level entry, and the name the bundle keeps.
pub const BUNDLE_NAME: &str = "Vitals.app";

// Hard ceilings on everything an update can make this process fetch or
// write. The real numbers are tiny — the binary is ~1.4 MB and the
// release tarball ~1.8 MB — so every limit below is one to two orders
// of magnitude of headroom for growth, while still being a bound a
// hostile or broken server (or a compromised release asset) cannot
// spend past: no unbounded download filling the disk, no archive bomb
// unpacking until the volume is full. They are enforced while bytes
// stream (see `http.rs`) and before anything is unpacked (see
// `unpack_with_limits`), never after the fact.

/// `SHA256SUMS` is one line per asset; 1 MiB is thousands of assets.
pub const MAX_SUMS_BYTES: u64 = 1024 * 1024;

/// The tarball: ~55x the current artifact.
pub const MAX_ARCHIVE_BYTES: u64 = 100 * 1024 * 1024;

/// Total unpacked size across every entry: ~350x the current bundle,
/// and 5x the largest tarball that may arrive, so even a maximally
/// compressible archive is bounded.
const MAX_UNPACKED_BYTES: u64 = 500 * 1024 * 1024;

/// Entry count: the bundle has a handful of files; 10,000 is room for
/// a future that ships resources, not for an inode flood.
const MAX_ARCHIVE_ENTRIES: usize = 10_000;

/// The unpack ceilings, as a value so tests can inject small ones
/// instead of building a 500 MB archive to prove the bound.
#[derive(Clone, Copy)]
struct UnpackLimits {
    max_total_bytes: u64,
    max_entries: usize,
}

const UNPACK_LIMITS: UnpackLimits = UnpackLimits {
    max_total_bytes: MAX_UNPACKED_BYTES,
    max_entries: MAX_ARCHIVE_ENTRIES,
};

/// A downloaded, verified, unpacked bundle waiting in a staging directory.
///
/// Dropping it without calling `swap_into` deletes the directory.
pub struct Staged {
    dir: PathBuf,
    app: PathBuf,
    signature_checked: bool,
    swapped: bool,
}

impl Staged {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The unpacked `Vitals.app` inside the staging directory.
    pub fn app(&self) -> &Path {
        &self.app
    }

    /// Whether step 4 verified the signature, or skipped it because the
    /// running copy has no Team ID.
    pub fn signature_checked(&self) -> bool {
        self.signature_checked
    }

    /// Step 6: replace the bundle at `app_url` with the staged one, then
    /// remove the staging directory. The running process keeps its mapped
    /// binary; only the path changes owner.
    pub fn swap_into(mut self, app_url: &Path) -> Result<(), UpdateError> {
        let original = file_url(app_url);
        let replacement = file_url(&self.app);
        NSFileManager::defaultManager()
            .replaceItemAtURL_withItemAtURL_backupItemName_options_resultingItemURL_error(
                &original,
                &replacement,
                None,
                // `UsingNewMetadataOnly`, not `empty()` (I5): Apple documents
                // the default (`0`) as preserving/merging the *original*
                // item's metadata. An `/Applications/Vitals.app` installed
                // from the DMG carries `com.apple.quarantine`; merging that
                // onto the freshly-downloaded, hash- and signature-verified
                // bundle would defeat the no-quarantine promise (spec §4)
                // for a property nothing in the tarball itself carries.
                NSFileManagerItemReplacementOptions::UsingNewMetadataOnly,
                None,
            )
            .map_err(|e| {
                UpdateError::Io(format!(
                    "replacing {}: {}",
                    app_url.display(),
                    e.localizedDescription()
                ))
            })?;
        self.swapped = true;
        let _ = std::fs::remove_dir_all(&self.dir);
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.swapped {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Steps 1–4: stage next to `app_url`, download, verify, unpack, check.
pub fn prepare(source: &Source, release: &Release, app_url: &Path) -> Result<Staged, UpdateError> {
    prepare_in(staging_dir(app_url)?, source, release)
}

/// `prepare` with a caller-chosen staging directory, which must exist and
/// be empty. It is removed on failure. Tests use this to know where the
/// staging directory was after a failure that returned no `Staged`.
pub fn prepare_in(dir: PathBuf, source: &Source, release: &Release) -> Result<Staged, UpdateError> {
    let mut staged = Staged {
        app: dir.join(BUNDLE_NAME),
        dir,
        signature_checked: false,
        swapped: false,
    };

    // Checked first, but after `staged` exists: a failing check returns
    // through `Staged`'s `Drop`, which removes the staging directory.
    if !release.archive_url.starts_with(&source.download_base) {
        return Err(UpdateError::BadRelease(format!(
            "{} is not under {}",
            release.archive_url, source.download_base
        )));
    }

    // Step 2: download, each under its ceiling. The sums first, so a
    // bad tarball is never kept. An over-limit body aborts the transfer
    // mid-stream and returns through `Staged`'s `Drop`, which removes
    // the staging directory — partial downloads included.
    let sums_path = http::download(&release.sums_url, &staged.dir, MAX_SUMS_BYTES)?;
    let archive_path = http::download(&release.archive_url, &staged.dir, MAX_ARCHIVE_BYTES)?;

    // Step 3: verify.
    let sums = std::fs::read_to_string(&sums_path)?;
    let expected = expected_sum(&sums, &release.archive_name).ok_or_else(|| {
        UpdateError::BadRelease(format!(
            "SHA256SUMS has no entry for {}",
            release.archive_name
        ))
    })?;
    if sha256_of(&archive_path)? != expected {
        return Err(UpdateError::BadChecksum);
    }

    // Step 4: unpack, then the version inside, then the signature.
    unpack(&archive_path, &staged.dir)?;
    let found = bundle_version(&staged.app)?;
    if found != release.version {
        return Err(UpdateError::BadRelease(format!(
            "the archive contains Vitals {found}, not {}",
            release.version
        )));
    }
    match codesign::team_id_of_self() {
        Some(team) => {
            codesign::verify_team(&staged.app, &team).map_err(UpdateError::BadSignature)?;
            staged.signature_checked = true;
        }
        None => eprintln!(
            "vitals: the running copy has no Team ID (ad-hoc signature); skipping the signature check on Vitals {}",
            release.version
        ),
    }
    Ok(staged)
}

/// The whole install: prepare, spawn the helper, swap. The helper is
/// cancelled if the swap fails, so nothing relaunches an unchanged bundle.
/// The caller terminates the app afterwards, on the main thread.
pub fn run(source: &Source, release: &Release, app_url: &Path) -> Result<(), UpdateError> {
    let staged = prepare(source, release, app_url)?;
    let helper = Helper::spawn(std::process::id(), app_url)?;
    match staged.swap_into(app_url) {
        Ok(()) => Ok(()),
        Err(e) => {
            helper.cancel();
            Err(e)
        }
    }
}

/// Step 5: the `vitals relaunch` helper, waiting for this process to exit.
pub struct Helper(Child);

impl Helper {
    pub fn spawn(parent: u32, app_url: &Path) -> Result<Helper, UpdateError> {
        let exe = std::env::current_exe()?;
        let child = Command::new(exe)
            .args(["relaunch", "--parent", &parent.to_string(), "--app"])
            .arg(app_url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| UpdateError::Io(format!("spawning the relaunch helper: {e}")))?;
        Ok(Helper(child))
    }

    /// SIGTERM the helper (it is blocked in `kevent`, so this is the only
    /// way to stop it) and reap it.
    pub fn cancel(mut self) {
        // SAFETY: `id()` is the pid of a child this process spawned and has
        // not yet reaped, so it cannot have been reused.
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

/// Step 1: a fresh directory on the same volume as `app_url`, created by
/// Foundation for exactly this purpose (`NSItemReplacementDirectory`).
fn staging_dir(app_url: &Path) -> Result<PathBuf, UpdateError> {
    let near = file_url(app_url);
    let url = NSFileManager::defaultManager()
        .URLForDirectory_inDomain_appropriateForURL_create_error(
            NSSearchPathDirectory::ItemReplacementDirectory,
            NSSearchPathDomainMask::UserDomainMask,
            Some(&near),
            true,
        )
        .map_err(|e| {
            UpdateError::Io(format!(
                "creating a staging directory next to {}: {}",
                app_url.display(),
                e.localizedDescription()
            ))
        })?;
    let path = url
        .path()
        .ok_or_else(|| UpdateError::Io("staging directory has no path".into()))?;
    Ok(PathBuf::from(path.to_string()))
}

fn file_url(path: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
}

fn sha256_of(path: &Path) -> Result<[u8; 32], UpdateError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Unpack `archive` into `into`, requiring its top level to be exactly
/// `Vitals.app`, under the production ceilings.
fn unpack(archive: &Path, into: &Path) -> Result<(), UpdateError> {
    unpack_with_limits(archive, into, UNPACK_LIMITS)
}

/// Two passes over the gzip stream: a listing, then the unpack, so
/// nothing is written before the shape is known. The listing pass is
/// also where the ceilings bite: entry count and the sum of declared
/// sizes are checked as the headers stream past, so an archive bomb is
/// refused before a single byte of it reaches the disk. Declared sizes
/// are what the unpack pass will write — a tar entry's data is exactly
/// its header's size — and the unpack pass counts again as it goes, so
/// even an archive that changed between the passes (it cannot: it is a
/// file in the private staging directory) could not write past the
/// bound. On any refusal the caller drops `Staged`, which removes the
/// staging directory and whatever partial unpack it holds.
fn unpack_with_limits(
    archive: &Path,
    into: &Path,
    limits: UnpackLimits,
) -> Result<(), UpdateError> {
    let mut top = BTreeSet::new();
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut listing = tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive)?));
    for entry in listing.entries()? {
        let entry = entry?;
        entries += 1;
        if entries > limits.max_entries {
            return Err(UpdateError::BadRelease(format!(
                "archive has more than {} entries",
                limits.max_entries
            )));
        }
        total_bytes = total_bytes
            .checked_add(entry.size())
            .ok_or_else(|| UpdateError::BadRelease("archive entry sizes overflow".to_string()))?;
        if total_bytes > limits.max_total_bytes {
            return Err(UpdateError::BadRelease(format!(
                "archive unpacks to more than {} bytes",
                limits.max_total_bytes
            )));
        }
        let path = entry.path()?;
        let first = path
            .components()
            .find_map(|c| match c {
                std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
            .ok_or_else(|| {
                UpdateError::BadRelease(format!("archive entry with no name: {}", path.display()))
            })?;
        top.insert(first);
    }
    if top.len() != 1 || !top.contains(BUNDLE_NAME) {
        return Err(UpdateError::BadRelease(format!(
            "archive top level is {top:?}, expected exactly [{BUNDLE_NAME:?}]"
        )));
    }

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive)?));
    // Nothing in the fresh staging directory may be replaced, and the crate
    // rejects entries that would escape `into`. Extended attributes are not
    // unpacked (the default), so no quarantine flag arrives with the bytes;
    // modes are applied masked to 0o777, so executable bits do.
    archive.set_overwrite(false);
    let mut written = 0u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        written = written
            .checked_add(entry.size())
            .ok_or_else(|| UpdateError::BadRelease("archive entry sizes overflow".to_string()))?;
        if written > limits.max_total_bytes {
            return Err(UpdateError::BadRelease(format!(
                "archive unpacks to more than {} bytes",
                limits.max_total_bytes
            )));
        }
        if !entry.unpack_in(into)? {
            return Err(UpdateError::BadRelease(format!(
                "archive entry escapes the staging directory: {}",
                entry.path()?.display()
            )));
        }
    }
    Ok(())
}

/// `CFBundleShortVersionString` of the bundle at `app`.
///
/// `NSDictionary`'s own `dictionaryWithContentsOfURL` is deprecated in
/// favour of no replacement Apple documents for Rust's purposes; its
/// `NSMutableDictionary` sibling (a subclass, so `objectForKey` below still
/// resolves through `Deref`) is the same read, not deprecated.
fn bundle_version(app: &Path) -> Result<Version, UpdateError> {
    let plist = app.join("Contents/Info.plist");
    let url = file_url(&plist);
    // SAFETY: `url` is a file URL; Foundation returns `None` for anything
    // that is not a property list rather than trusting the bytes.
    let dict: Retained<NSMutableDictionary<NSString, AnyObject>> =
        unsafe { NSMutableDictionary::dictionaryWithContentsOfURL(&url) }.ok_or_else(|| {
            UpdateError::BadRelease(format!(
                "{} is missing or not a property list",
                plist.display()
            ))
        })?;
    let value = dict
        .objectForKey(&NSString::from_str("CFBundleShortVersionString"))
        .ok_or_else(|| {
            UpdateError::BadRelease("Info.plist has no CFBundleShortVersionString".into())
        })?;
    let text = value
        .downcast_ref::<NSString>()
        .ok_or_else(|| {
            UpdateError::BadRelease("CFBundleShortVersionString is not a string".into())
        })?
        .to_string();
    Version::parse(&text)
        .map_err(|e| UpdateError::BadRelease(format!("CFBundleShortVersionString: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gzipped tar of `entries` (path, contents), written to a file in
    /// `dir`. Small limits are injected by the tests, so no fixture here
    /// is anywhere near the production ceilings.
    fn make_archive(dir: &Path, entries: &[(&str, &[u8])]) -> PathBuf {
        let path = dir.join("Vitals.tar.gz");
        let file = File::create(&path).unwrap();
        let gz = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (name, contents) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, *contents).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        path
    }

    #[test]
    fn an_archive_over_the_unpacked_limit_is_refused_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_archive(dir.path(), &[("Vitals.app/big", &[b'x'; 64])]);
        let into = tempfile::tempdir().unwrap();
        let limits = UnpackLimits {
            max_total_bytes: 16,
            max_entries: 100,
        };
        match unpack_with_limits(&archive, into.path(), limits) {
            Err(UpdateError::BadRelease(reason)) => {
                assert!(reason.contains("more than 16 bytes"), "{reason}")
            }
            other => panic!("expected BadRelease(limit), got {other:?}"),
        }
        // Refused in the listing pass: nothing was unpacked.
        assert!(!into.path().join(BUNDLE_NAME).exists());
    }

    #[test]
    fn an_archive_over_the_entry_limit_is_refused_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_archive(
            dir.path(),
            &[
                ("Vitals.app/a", b"a"),
                ("Vitals.app/b", b"b"),
                ("Vitals.app/c", b"c"),
            ],
        );
        let into = tempfile::tempdir().unwrap();
        let limits = UnpackLimits {
            max_total_bytes: 1024,
            max_entries: 2,
        };
        match unpack_with_limits(&archive, into.path(), limits) {
            Err(UpdateError::BadRelease(reason)) => {
                assert!(reason.contains("more than 2 entries"), "{reason}")
            }
            other => panic!("expected BadRelease(limit), got {other:?}"),
        }
        assert!(!into.path().join(BUNDLE_NAME).exists());
    }

    #[test]
    fn an_archive_within_the_limits_unpacks() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_archive(
            dir.path(),
            &[
                ("Vitals.app/Contents/Info.plist", b"plist"),
                ("Vitals.app/Contents/MacOS/vitals", b"binary"),
            ],
        );
        let into = tempfile::tempdir().unwrap();
        let limits = UnpackLimits {
            max_total_bytes: 1024,
            max_entries: 100,
        };
        unpack_with_limits(&archive, into.path(), limits).unwrap();
        assert_eq!(
            std::fs::read(into.path().join("Vitals.app/Contents/MacOS/vitals")).unwrap(),
            b"binary"
        );
    }
}
