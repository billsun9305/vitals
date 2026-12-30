//! Staging, downloading, verifying and unpacking an update, and swapping
//! it into place. Everything here runs on the installer's worker thread;
//! nothing touches AppKit.
//!
//! The order is the design's: stage next to the bundle (same volume, so
//! the final swap is a rename), re-read `releases/latest` to confirm the
//! release being installed is still the one offered (it may have been
//! withdrawn since the check that found it), download `SHA256SUMS` then
//! the tarball, check the hash, unpack, check the version inside, check
//! the signature, re-read `releases/latest` once more, spawn the relaunch
//! helper, swap. The first failure stops the run and `Staged`'s `Drop`
//! removes the staging directory, so the installed bundle is untouched by
//! anything but a successful `swap_into`.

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
use super::release::{
    ensure_still_latest, expected_sum, parse_latest, Release, Source, UpdateError, Version,
};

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

/// One entry: the largest file in the bundle is the ~1.4 MB binary, so
/// 256 MiB is two orders of magnitude of growth, while still refusing
/// a single entry that tries to spend half the total budget at once.
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;

/// The unpack ceilings, as a value so tests can inject small ones
/// instead of building a 500 MB archive to prove the bound.
#[derive(Clone, Copy)]
struct UnpackLimits {
    max_total_bytes: u64,
    max_entry_bytes: u64,
    max_entries: usize,
}

const UNPACK_LIMITS: UnpackLimits = UnpackLimits {
    max_total_bytes: MAX_UNPACKED_BYTES,
    max_entry_bytes: MAX_ENTRY_BYTES,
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

    // The release may have sat in the menu for days, or been parked
    // behind an in-flight check: before spending a download on it,
    // confirm it is still the latest one offered. A withdrawal found
    // here returns through `Staged`'s `Drop`, like every other failure.
    revalidate(source, release)?;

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

/// Re-read `releases/latest` and confirm `release` is still the release
/// on offer — same version, same asset URLs (see `ensure_still_latest`).
///
/// Fail-closed on every path: a network failure aborts the install rather
/// than waving through a release that might have been withdrawn, and a
/// `latest` that no longer parses as an installable release (its assets
/// deleted, the release turned back into a draft or a pre-release) is a
/// withdrawal, not a reason to install the parked copy anyway.
fn revalidate(source: &Source, release: &Release) -> Result<(), UpdateError> {
    let json = http::fetch(&source.api_latest)?;
    let latest = parse_latest(&json, source).map_err(|e| match e {
        UpdateError::BadRelease(reason) => UpdateError::Withdrawn(format!(
            "Vitals {} is no longer offered as an installable release ({reason}); it was not installed",
            release.version
        )),
        other => other,
    })?;
    ensure_still_latest(release, &latest)
}

/// The whole install: prepare, spawn the helper, swap. The helper is
/// cancelled if the swap fails, so nothing relaunches an unchanged bundle.
/// The caller terminates the app afterwards, on the main thread.
pub fn run(source: &Source, release: &Release, app_url: &Path) -> Result<(), UpdateError> {
    let staged = prepare(source, release, app_url)?;
    // `prepare` revalidated before downloading; do it again now that the
    // bundle is staged, so a withdrawal that landed while the tarball
    // was in flight still stops the swap. On failure `staged` drops and
    // removes the staging directory, downloaded bundle included, and no
    // helper has been spawned yet.
    revalidate(source, release)?;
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
///
/// Path safety is checked explicitly in the listing pass
/// ([`validate_entry`]) rather than left to the tar crate's defaults:
/// no absolute paths, no `..`, no entry outside `Vitals.app`, no
/// device/fifo/sparse entries, and link targets that stay inside the
/// bundle. The crate's own escape check in `unpack_in` remains as a
/// second line of defence, and the unpack pass re-validates each
/// entry before writing it.
fn unpack_with_limits(
    archive: &Path,
    into: &Path,
    limits: UnpackLimits,
) -> Result<(), UpdateError> {
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut symlinks: BTreeSet<PathBuf> = BTreeSet::new();
    let mut regular_files: BTreeSet<PathBuf> = BTreeSet::new();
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
        if entry.size() > limits.max_entry_bytes {
            return Err(UpdateError::BadRelease(format!(
                "archive entry {} is {} bytes, more than the {} byte limit",
                entry.path()?.display(),
                entry.size(),
                limits.max_entry_bytes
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
        let path = validate_entry(&entry)?;
        match entry.header().entry_type() {
            tar::EntryType::Regular => {
                regular_files.insert(path.clone());
            }
            tar::EntryType::Symlink => {
                symlinks.insert(path.clone());
            }
            tar::EntryType::Link => {
                // `validate_entry` checked the target's shape; the
                // target must also be a regular file already seen, so
                // a hardlink cannot point at a path the archive never
                // wrote (which the unpack pass would resolve against
                // whatever is on disk).
                let target = entry
                    .link_name()?
                    .ok_or_else(|| bad_entry(&path, "hardlink with no target"))?;
                let target = normalized_entry_path(&target)?;
                if !regular_files.contains(&target) {
                    return Err(bad_entry(
                        &path,
                        &format!(
                            "hardlink target {} is not an earlier regular file in the archive",
                            target.display()
                        ),
                    ));
                }
            }
            _ => {}
        }
        paths.push(path);
    }
    if paths.is_empty() {
        return Err(UpdateError::BadRelease(
            "archive is empty, expected exactly [\"Vitals.app\"]".to_string(),
        ));
    }
    // No entry may be written *through* a symlink the archive itself
    // plants: `Vitals.app/link -> <inside>` is legitimate on its own,
    // but a later `Vitals.app/link/evil` would be written wherever the
    // link resolves. A real bundle stores files under the real
    // directory and links to it, never the other way round.
    for path in &paths {
        if let Some(link) = symlinks
            .iter()
            .find(|link| path != *link && path.starts_with(link))
        {
            return Err(bad_entry(
                path,
                &format!(
                    "entry is written through archive symlink {}",
                    link.display()
                ),
            ));
        }
    }

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive)?));
    // Nothing in the fresh staging directory may be replaced.
    // Extended attributes are not unpacked (the default), so no
    // quarantine flag arrives with the bytes; modes are applied
    // masked to 0o777, so executable bits do.
    archive.set_overwrite(false);
    let mut written = 0u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        validate_entry(&entry)?;
        if entry.size() > limits.max_entry_bytes {
            return Err(UpdateError::BadRelease(format!(
                "archive entry {} is {} bytes, more than the {} byte limit",
                entry.path()?.display(),
                entry.size(),
                limits.max_entry_bytes
            )));
        }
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

fn bad_entry(path: &Path, reason: &str) -> UpdateError {
    UpdateError::BadRelease(format!("archive entry {}: {reason}", path.display()))
}

/// An entry path reduced to its normal components, or refused:
/// absolute paths and `..` are traversal, and the first component
/// must be the bundle. `.` components are dropped (`./Vitals.app/…`
/// is how some tar writers spell the same archive).
fn normalized_entry_path(path: &Path) -> Result<PathBuf, UpdateError> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(name) => normalized.push(name),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(bad_entry(path, "path contains `..`"));
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(bad_entry(path, "path is absolute"));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(bad_entry(path, "entry with no name"));
    }
    if normalized.components().next()
        != Some(std::path::Component::Normal(std::ffi::OsStr::new(
            BUNDLE_NAME,
        )))
    {
        return Err(bad_entry(path, &format!("entry is outside {BUNDLE_NAME}")));
    }
    Ok(normalized)
}

/// The shape checks every entry must pass before anything is
/// written, returning its normalized path. Only regular files,
/// directories and links belong in an app bundle; a device, fifo or
/// sparse entry is refused rather than interpreted. Link targets
/// must stay inside the bundle: a symlink's target is resolved
/// lexically against the link's directory (a legitimate bundle
/// symlink — `Contents/Frameworks/X.framework/Versions/Current -> A`
/// — resolves inside), and a hardlink's target is an archive member
/// name, held to the same path rules as an entry.
fn validate_entry<R: Read>(entry: &tar::Entry<'_, R>) -> Result<PathBuf, UpdateError> {
    let path = normalized_entry_path(&entry.path()?)?;
    match entry.header().entry_type() {
        tar::EntryType::Regular | tar::EntryType::Directory => {}
        tar::EntryType::Symlink => {
            let target = entry
                .link_name()?
                .ok_or_else(|| bad_entry(&path, "symlink with no target"))?;
            validate_symlink_target(&path, &target)?;
        }
        tar::EntryType::Link => {
            let target = entry
                .link_name()?
                .ok_or_else(|| bad_entry(&path, "hardlink with no target"))?;
            normalized_entry_path(&target).map_err(|_| {
                bad_entry(
                    &path,
                    &format!("hardlink target {} escapes the bundle", target.display()),
                )
            })?;
        }
        other => {
            return Err(bad_entry(
                &path,
                &format!("unsupported entry type {other:?}"),
            ));
        }
    }
    Ok(path)
}

/// Resolve `target` lexically from `link`'s directory. Every `..`
/// must have a component to pop, the target must not be absolute,
/// and where it lands must be inside `Vitals.app` — not merely
/// inside the staging directory, so `Vitals.app/link -> ../outside`
/// is refused even though the staging directory would contain it.
fn validate_symlink_target(link: &Path, target: &Path) -> Result<(), UpdateError> {
    let mut resolved: Vec<std::ffi::OsString> = link
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(name) => Some(name.to_os_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    for component in target.components() {
        match component {
            std::path::Component::Normal(name) => resolved.push(name.to_os_string()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if resolved.pop().is_none() {
                    return Err(bad_entry(
                        link,
                        &format!("symlink target {} escapes the bundle", target.display()),
                    ));
                }
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(bad_entry(
                    link,
                    &format!("symlink target {} is absolute", target.display()),
                ));
            }
        }
    }
    if resolved.first().map(|first| first.as_os_str()) != Some(std::ffi::OsStr::new(BUNDLE_NAME)) {
        return Err(bad_entry(
            link,
            &format!("symlink target {} escapes the bundle", target.display()),
        ));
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

    /// Small limits, injected so no fixture here is anywhere near the
    /// production ceilings.
    fn limits() -> UnpackLimits {
        UnpackLimits {
            max_total_bytes: 1024,
            max_entry_bytes: 1024,
            max_entries: 100,
        }
    }

    /// A gzipped tar of `entries` (path, contents), written to a file
    /// in `dir`.
    fn make_archive(dir: &Path, entries: &[(&str, &[u8])]) -> PathBuf {
        let raw: Vec<(&str, tar::EntryType, Option<&str>, &[u8])> = entries
            .iter()
            .map(|(name, contents)| (*name, tar::EntryType::Regular, None, *contents))
            .collect();
        make_raw_archive(dir, &raw)
    }

    /// A gzipped tar written header-field by header-field, bypassing
    /// the tar crate's own path validation on the writing side — the
    /// only way to build the hostile archives below, since
    /// `Builder::append_data` refuses to write them. A hostile
    /// release asset is under no such constraint.
    fn make_raw_archive(
        dir: &Path,
        entries: &[(&str, tar::EntryType, Option<&str>, &[u8])],
    ) -> PathBuf {
        let path = dir.join("Vitals.tar.gz");
        let file = File::create(&path).unwrap();
        let gz = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (name, entry_type, link, contents) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*entry_type);
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            assert!(name.len() < 100, "fixture name too long: {name}");
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            if let Some(link) = link {
                assert!(link.len() < 100, "fixture link too long: {link}");
                header.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
            }
            header.set_cksum();
            tar.append(&header, *contents).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        path
    }

    /// Unpack expecting refusal in the listing pass: the reason, and
    /// proof nothing was written.
    fn refused(archive: &Path, limits: UnpackLimits) -> String {
        let into = tempfile::tempdir().unwrap();
        match unpack_with_limits(archive, into.path(), limits) {
            Err(UpdateError::BadRelease(reason)) => {
                assert_eq!(
                    std::fs::read_dir(into.path()).unwrap().count(),
                    0,
                    "refused archive still wrote into the staging directory"
                );
                reason
            }
            other => panic!("expected BadRelease refusal, got {other:?}"),
        }
    }

    #[test]
    fn an_archive_over_the_unpacked_limit_is_refused_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_archive(dir.path(), &[("Vitals.app/big", &[b'x'; 64])]);
        let reason = refused(
            &archive,
            UnpackLimits {
                max_total_bytes: 16,
                ..limits()
            },
        );
        assert!(reason.contains("more than 16 bytes"), "{reason}");
    }

    #[test]
    fn an_entry_over_the_single_entry_limit_is_refused_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_archive(dir.path(), &[("Vitals.app/big", &[b'x'; 64])]);
        let reason = refused(
            &archive,
            UnpackLimits {
                max_entry_bytes: 16,
                ..limits()
            },
        );
        assert!(reason.contains("more than the 16 byte limit"), "{reason}");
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
        let reason = refused(
            &archive,
            UnpackLimits {
                max_entries: 2,
                ..limits()
            },
        );
        assert!(reason.contains("more than 2 entries"), "{reason}");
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
        unpack_with_limits(&archive, into.path(), limits()).unwrap();
        assert_eq!(
            std::fs::read(into.path().join("Vitals.app/Contents/MacOS/vitals")).unwrap(),
            b"binary"
        );
    }

    #[test]
    fn path_traversal_and_absolute_paths_are_refused() {
        for name in [
            "../evil",
            "Vitals.app/../../evil",
            "Vitals.app/Contents/../../../evil",
            "/tmp/evil",
            "/Applications/Vitals.app/evil",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let archive = make_raw_archive(
                dir.path(),
                &[
                    (
                        "Vitals.app/Contents/Info.plist",
                        tar::EntryType::Regular,
                        None,
                        b"plist",
                    ),
                    (name, tar::EntryType::Regular, None, b"evil"),
                ],
            );
            let reason = refused(&archive, limits());
            assert!(
                reason.contains("..") || reason.contains("absolute"),
                "{name}: {reason}"
            );
        }
    }

    #[test]
    fn an_entry_outside_the_bundle_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_archive(
            dir.path(),
            &[
                ("Vitals.app/Contents/Info.plist", b"plist"),
                ("Other.app/evil", b"evil"),
            ],
        );
        let reason = refused(&archive, limits());
        assert!(reason.contains("outside Vitals.app"), "{reason}");
    }

    #[test]
    fn a_symlink_pointing_outside_the_bundle_is_refused() {
        // `Contents/link` resolving to `Vitals.app/outside`
        // (`../outside`) would still be inside the bundle; these
        // all land outside it or are absolute.
        for target in [
            "/etc/passwd",
            "../../etc/passwd",
            "../../outside",
            "../../../outside",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let archive = make_raw_archive(
                dir.path(),
                &[
                    (
                        "Vitals.app/Contents/Info.plist",
                        tar::EntryType::Regular,
                        None,
                        b"plist",
                    ),
                    (
                        "Vitals.app/Contents/link",
                        tar::EntryType::Symlink,
                        Some(target),
                        b"",
                    ),
                ],
            );
            let reason = refused(&archive, limits());
            assert!(reason.contains("symlink target"), "{target}: {reason}");
        }
    }

    #[test]
    fn an_entry_written_through_an_archive_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_raw_archive(
            dir.path(),
            &[
                (
                    "Vitals.app/Contents/real/file",
                    tar::EntryType::Regular,
                    None,
                    b"real",
                ),
                (
                    "Vitals.app/Contents/link",
                    tar::EntryType::Symlink,
                    Some("real"),
                    b"",
                ),
                (
                    "Vitals.app/Contents/link/evil",
                    tar::EntryType::Regular,
                    None,
                    b"evil",
                ),
            ],
        );
        let reason = refused(&archive, limits());
        assert!(reason.contains("through archive symlink"), "{reason}");
    }

    #[test]
    fn a_hardlink_pointing_outside_the_bundle_is_refused() {
        for target in ["../../etc/passwd", "/etc/passwd", "Other.app/file"] {
            let dir = tempfile::tempdir().unwrap();
            let archive = make_raw_archive(
                dir.path(),
                &[
                    (
                        "Vitals.app/Contents/Info.plist",
                        tar::EntryType::Regular,
                        None,
                        b"plist",
                    ),
                    (
                        "Vitals.app/Contents/link",
                        tar::EntryType::Link,
                        Some(target),
                        b"",
                    ),
                ],
            );
            let reason = refused(&archive, limits());
            assert!(reason.contains("hardlink target"), "{target}: {reason}");
        }
    }

    #[test]
    fn a_hardlink_to_a_file_the_archive_never_wrote_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_raw_archive(
            dir.path(),
            &[(
                "Vitals.app/Contents/link",
                tar::EntryType::Link,
                Some("Vitals.app/Contents/not-in-archive"),
                b"",
            )],
        );
        let reason = refused(&archive, limits());
        assert!(reason.contains("not an earlier regular file"), "{reason}");
    }

    #[test]
    fn a_fifo_entry_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_raw_archive(
            dir.path(),
            &[("Vitals.app/Contents/pipe", tar::EntryType::Fifo, None, b"")],
        );
        let reason = refused(&archive, limits());
        assert!(reason.contains("unsupported entry type"), "{reason}");
    }

    #[test]
    fn a_legitimate_bundle_symlink_unpacks() {
        // The framework shape: real files under `Versions/A`, and
        // `Versions/Current -> A` beside them.
        let dir = tempfile::tempdir().unwrap();
        let archive = make_raw_archive(
            dir.path(),
            &[
                (
                    "Vitals.app/Contents/Frameworks/X.framework/Versions/A/X",
                    tar::EntryType::Regular,
                    None,
                    b"framework",
                ),
                (
                    "Vitals.app/Contents/Frameworks/X.framework/Versions/Current",
                    tar::EntryType::Symlink,
                    Some("A"),
                    b"",
                ),
                (
                    "Vitals.app/Contents/Frameworks/X.framework/X",
                    tar::EntryType::Symlink,
                    Some("Versions/Current/X"),
                    b"",
                ),
            ],
        );
        let into = tempfile::tempdir().unwrap();
        unpack_with_limits(&archive, into.path(), limits()).unwrap();
        let framework = into
            .path()
            .join("Vitals.app/Contents/Frameworks/X.framework");
        assert_eq!(
            std::fs::read_link(framework.join("Versions/Current")).unwrap(),
            Path::new("A")
        );
        assert_eq!(std::fs::read(framework.join("X")).unwrap(), b"framework");
    }

    #[test]
    fn a_legitimate_hardlink_unpacks() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_raw_archive(
            dir.path(),
            &[
                (
                    "Vitals.app/Contents/MacOS/vitals",
                    tar::EntryType::Regular,
                    None,
                    b"binary",
                ),
                (
                    "Vitals.app/Contents/MacOS/vitals-copy",
                    tar::EntryType::Link,
                    Some("Vitals.app/Contents/MacOS/vitals"),
                    b"",
                ),
            ],
        );
        let into = tempfile::tempdir().unwrap();
        unpack_with_limits(&archive, into.path(), limits()).unwrap();
        assert_eq!(
            std::fs::read(into.path().join("Vitals.app/Contents/MacOS/vitals-copy")).unwrap(),
            b"binary"
        );
    }
}
