//! HTTP over `NSURLSession`, with a hard ceiling on every body.
//!
//! Two entry points: `fetch` (a small body into memory) and `download`
//! (a body streamed to a file). Both block the calling thread — they are
//! only ever called from the checker's and the installer's worker
//! threads — and both build a fresh ephemeral session per call and
//! invalidate it afterwards, so nothing lingers between checks (the
//! idle budget in `docs/budget.md`). Two timeouts bound that:
//! `timeoutIntervalForRequest` caps idle time (10 s between bytes) and
//! `timeoutIntervalForResource` caps the whole transfer (10 min),
//! because the idle timer alone resets on every byte and a trickling
//! connection could otherwise hold the session, the worker thread and
//! its socket open forever — nothing of a request may outlive it.
//!
//! The size ceiling is enforced *while the body streams*, not after it
//! has landed: a delegate receives each chunk, counts it, and cancels
//! the task the moment the count crosses the caller's limit (a
//! `Content-Length` already over the limit is refused before the first
//! byte). The completion-handler API this replaced could only report a
//! finished download, which for a hostile or broken server means the
//! disk and the memory are spent before anyone gets to say no. What
//! the limits are is the caller's business — see `install.rs` for the
//! sums/tarball numbers and why they are what they are.
//!
//! Delegate callbacks run on a queue of the session's choosing, never
//! on the caller's thread, so they must not hand Objective-C objects
//! back across: they copy what they need into plain Rust values behind
//! a mutex and send the result down an `mpsc` channel, the same rule
//! `tray/child.rs` follows for the launch completion handler.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex};

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_foundation::{
    NSData, NSError, NSHTTPURLResponse, NSMutableURLRequest, NSString, NSURLResponse, NSURLSession,
    NSURLSessionConfiguration, NSURLSessionDataDelegate, NSURLSessionDataTask,
    NSURLSessionDelegate, NSURLSessionResponseDisposition, NSURLSessionTask,
    NSURLSessionTaskDelegate,
};

use super::release::UpdateError;

/// Seconds a request may wait for the server between bytes. This is
/// `timeoutIntervalForRequest`, not a cap on a transfer in progress, so a
/// slow download of the tarball is not cut off half way.
pub const TIMEOUT_S: f64 = 10.0;

/// Seconds a whole transfer may take, start to finish. This is
/// `timeoutIntervalForResource`: unlike `TIMEOUT_S`, it does not reset when
/// a byte arrives, so it is what bounds a connection that trickles one byte
/// every few seconds and would otherwise never trip the idle timeout. Ten
/// minutes is far more than a ~10 MB tarball needs on a slow link.
const RESOURCE_TIMEOUT_S: f64 = 600.0;

/// Ceiling for the `releases/latest` JSON `fetch` reads into memory. The
/// real document is a few KB plus release notes; 10 MiB is generous
/// headroom for notes nobody will write, and still a bound.
const MAX_JSON_BYTES: u64 = 10 * 1024 * 1024;

/// A request to `url` carrying exactly `headers`. Nothing else — no
/// token, no cookie. Shared by `fetch` and `download`, which each send a
/// different header set: see their own docs for why.
fn request(
    url: &str,
    headers: &[(&str, &str)],
) -> Result<Retained<NSMutableURLRequest>, UpdateError> {
    let ns_url = objc2_foundation::NSURL::URLWithString(&NSString::from_str(url))
        .ok_or_else(|| UpdateError::Http(format!("not a URL: {url}")))?;
    let req = NSMutableURLRequest::requestWithURL(&ns_url);
    for (field, value) in headers {
        req.setValue_forHTTPHeaderField(
            Some(&NSString::from_str(value)),
            &NSString::from_str(field),
        );
    }
    Ok(req)
}

/// Where a streamed body goes: memory for `fetch`, the destination file
/// for `download`, so a tarball never has to fit in RAM to be bounded.
enum Sink {
    Memory(Vec<u8>),
    File(std::fs::File),
}

/// Everything the delegate callbacks share. Behind a mutex because the
/// callbacks arrive on the session's queue while the caller waits on
/// the channel; in practice the queue is serial, so the lock is never
/// contended, but the type system does not know that.
struct DownloadState {
    max_bytes: u64,
    received: u64,
    sink: Sink,
    /// The first failure worth reporting, recorded where it happens so
    /// the cancellation it triggers (which completes with
    /// `NSURLErrorCancelled`) does not overwrite the real reason.
    failure: Option<String>,
    /// Whether a 2xx response was accepted. A completion with no
    /// response at all is an error, not an empty body.
    responded: bool,
    done: Option<mpsc::Sender<Result<Vec<u8>, String>>>,
}

struct DownloadIvars {
    state: Mutex<DownloadState>,
}

define_class!(
    // SAFETY:
    // - NSObject has no subclassing requirements.
    // - `CappedDownload` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "VitalsCappedDownload"]
    #[ivars = DownloadIvars]
    struct CappedDownload;

    impl CappedDownload {}

    unsafe impl NSObjectProtocol for CappedDownload {}

    unsafe impl NSURLSessionDelegate for CappedDownload {}

    unsafe impl NSURLSessionTaskDelegate for CappedDownload {
        // The trait's generated name, verbatim; renaming it would not implement it.
        #[allow(non_snake_case)]
        #[unsafe(method(URLSession:task:didCompleteWithError:))]
        fn URLSession_task_didCompleteWithError(
            &self,
            _session: &NSURLSession,
            _task: &NSURLSessionTask,
            error: Option<&NSError>,
        ) {
            let (done, result) = {
                let mut state = self.ivars().state.lock().unwrap();
                let result = if let Some(failure) = state.failure.take() {
                    Err(failure)
                } else if let Some(error) = error {
                    Err(error.localizedDescription().to_string())
                } else if !state.responded {
                    Err("no response".to_string())
                } else {
                    match std::mem::replace(&mut state.sink, Sink::Memory(Vec::new())) {
                        Sink::Memory(body) => Ok(body),
                        // The bytes are already in the file, written
                        // unbuffered as they arrived; nothing to hand back.
                        Sink::File(_) => Ok(Vec::new()),
                    }
                };
                (state.done.take(), result)
            };
            if let Some(done) = done {
                let _ = done.send(result);
            }
        }
    }

    unsafe impl NSURLSessionDataDelegate for CappedDownload {
        // The trait's generated name, verbatim; renaming it would not implement it.
        #[allow(non_snake_case)]
        #[unsafe(method(URLSession:dataTask:didReceiveResponse:completionHandler:))]
        unsafe fn URLSession_dataTask_didReceiveResponse_completionHandler(
            &self,
            _session: &NSURLSession,
            _data_task: &NSURLSessionDataTask,
            response: &NSURLResponse,
            completion_handler: &block2::DynBlock<dyn Fn(NSURLSessionResponseDisposition)>,
        ) {
            let disposition = {
                let mut state = self.ivars().state.lock().unwrap();
                // A declared length already over the ceiling is refused
                // before a byte of body is read. An undeclared length
                // (-1) is fine: the per-chunk count in didReceiveData is
                // the bound that cannot be lied to.
                let declared = response.expectedContentLength();
                let failure = match response.downcast_ref::<NSHTTPURLResponse>() {
                    Some(http) if !(200..300).contains(&http.statusCode()) => {
                        Some(format!("HTTP {}", http.statusCode()))
                    }
                    Some(_) if declared > 0 && declared as u64 > state.max_bytes => Some(format!(
                        "response is {declared} bytes, over the {}-byte limit",
                        state.max_bytes
                    )),
                    Some(_) => None,
                    None => Some("not an HTTP response".to_string()),
                };
                match failure {
                    Some(failure) => {
                        state.failure = Some(failure);
                        NSURLSessionResponseDisposition::Cancel
                    }
                    None => {
                        state.responded = true;
                        NSURLSessionResponseDisposition::Allow
                    }
                }
            };
            completion_handler.call((disposition,));
        }

        // The trait's generated name, verbatim; renaming it would not implement it.
        #[allow(non_snake_case)]
        #[unsafe(method(URLSession:dataTask:didReceiveData:))]
        fn URLSession_dataTask_didReceiveData(
            &self,
            _session: &NSURLSession,
            data_task: &NSURLSessionDataTask,
            data: &NSData,
        ) {
            let bytes = data.to_vec();
            let over = {
                let mut state = self.ivars().state.lock().unwrap();
                if state.failure.is_some() {
                    return;
                }
                // The count is checked before the chunk is kept, so at
                // most one chunk past the ceiling is ever in hand and
                // none of it is written anywhere.
                if state.received + bytes.len() as u64 > state.max_bytes {
                    state.failure = Some(format!(
                        "response exceeds the {}-byte limit",
                        state.max_bytes
                    ));
                    true
                } else {
                    state.received += bytes.len() as u64;
                    let written = match &mut state.sink {
                        Sink::Memory(body) => {
                            body.extend_from_slice(&bytes);
                            Ok(())
                        }
                        Sink::File(file) => file.write_all(&bytes),
                    };
                    match written {
                        Ok(()) => false,
                        Err(e) => {
                            state.failure = Some(format!("writing the download: {e}"));
                            true
                        }
                    }
                }
            };
            if over {
                data_task.cancel();
            }
        }
    }
);

impl CappedDownload {
    fn new(state: DownloadState) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DownloadIvars {
            state: Mutex::new(state),
        });
        // SAFETY: `init` on a freshly allocated `NSObject` subclass whose
        // ivars were just set is the designated initializer with no
        // further requirements.
        unsafe { msg_send![super(this), init] }
    }
}

/// `GET url` with `headers`, streaming the body into `sink` and refusing
/// anything over `max_bytes` as it arrives. Returns the body for a
/// memory sink, an empty vec for a file sink.
fn get_capped(
    url: &str,
    headers: &[(&str, &str)],
    max_bytes: u64,
    sink: Sink,
) -> Result<Vec<u8>, UpdateError> {
    let req = request(url, headers)?;
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, String>>();
    let delegate = CappedDownload::new(DownloadState {
        max_bytes,
        received: 0,
        sink,
        failure: None,
        responded: false,
        done: Some(tx),
    });
    let config = NSURLSessionConfiguration::ephemeralSessionConfiguration();
    config.setTimeoutIntervalForRequest(TIMEOUT_S);
    config.setTimeoutIntervalForResource(RESOURCE_TIMEOUT_S);
    // SAFETY: the delegate is a complete `NSURLSessionDataDelegate`; the
    // session retains it until invalidated, and `delegate` here keeps it
    // alive until the result is in either way. A nil queue means the
    // session creates a serial one for the callbacks.
    let session = unsafe {
        NSURLSession::sessionWithConfiguration_delegate_delegateQueue(
            &config,
            Some(ProtocolObject::from_ref(&*delegate)),
            None,
        )
    };
    let task = session.dataTaskWithRequest(&req);
    task.resume();
    let result = rx
        .recv()
        .map_err(|_| UpdateError::Http(format!("{url}: request abandoned")))?;
    session.finishTasksAndInvalidate();
    result.map_err(|reason| UpdateError::Http(format!("{url}: {reason}")))
}

/// `GET url`, the whole body in memory. For the `releases/latest` JSON —
/// the one request that actually goes to `api.github.com`, so it is the
/// only one that sends the GitHub REST headers.
pub fn fetch(url: &str) -> Result<Vec<u8>, UpdateError> {
    fetch_capped(url, MAX_JSON_BYTES)
}

fn fetch_capped(url: &str, max_bytes: u64) -> Result<Vec<u8>, UpdateError> {
    let user_agent = format!("vitals/{}", env!("CARGO_PKG_VERSION"));
    get_capped(
        url,
        &[
            ("Accept", "application/vnd.github+json"),
            ("X-GitHub-Api-Version", "2022-11-28"),
            ("User-Agent", user_agent.as_str()),
        ],
        max_bytes,
        Sink::Memory(Vec::new()),
    )
}

/// `GET url` to a file in `dir`, named after the URL's last path segment,
/// refusing a body over `max_bytes` while it streams. For `SHA256SUMS`
/// and the tarball — both served from `releases/download/…`, which 302s
/// to `objects.githubusercontent.com` (I3): the GitHub REST headers have
/// no business going there, and `Accept: application/vnd.github+json` on
/// a route that content-negotiates on `Accept` is exactly the kind of
/// thing that could turn a redirect into something else. Send only
/// `User-Agent` and a plain binary `Accept`.
///
/// A failed download leaves no file behind: the partial body of a
/// refused or interrupted transfer is removed, so nothing downstream
/// can mistake it for the real thing.
pub fn download(url: &str, dir: &Path, max_bytes: u64) -> Result<PathBuf, UpdateError> {
    let name = url
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty() && !n.contains('?'))
        .ok_or_else(|| UpdateError::Http(format!("no file name at the end of {url}")))?;
    let dest = dir.join(name);
    let file = std::fs::File::create(&dest)?;
    let user_agent = format!("vitals/{}", env!("CARGO_PKG_VERSION"));
    let result = get_capped(
        url,
        &[
            ("User-Agent", user_agent.as_str()),
            ("Accept", "application/octet-stream"),
        ],
        max_bytes,
        Sink::File(file),
    );
    match result {
        Ok(_) => Ok(dest),
        Err(e) => {
            let _ = std::fs::remove_file(&dest);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tiny_http::{Response, Server};

    /// A loopback server answering fixed routes on a background thread
    /// until dropped, recording every request header it sees.
    struct Fixture {
        base: String,
        server: Arc<Server>,
        thread: Option<std::thread::JoinHandle<()>>,
        headers: Arc<Mutex<Vec<(String, String)>>>,
    }

    fn serve(routes: Vec<(&'static str, u16, &'static [u8])>) -> Fixture {
        let server = Arc::new(Server::http("127.0.0.1:0").expect("bind loopback"));
        let port = server.server_addr().to_ip().expect("ip address").port();
        let headers = Arc::new(Mutex::new(Vec::new()));
        let (s, seen) = (Arc::clone(&server), Arc::clone(&headers));
        let thread = std::thread::spawn(move || {
            for request in s.incoming_requests() {
                for h in request.headers() {
                    seen.lock()
                        .unwrap()
                        .push((h.field.to_string(), h.value.to_string()));
                }
                let (status, body) = routes
                    .iter()
                    .find(|(path, _, _)| *path == request.url())
                    .map(|(_, status, body)| (*status, body.to_vec()))
                    .unwrap_or((404, b"not found".to_vec()));
                let _ = request.respond(Response::from_data(body).with_status_code(status));
            }
        });
        Fixture {
            base: format!("http://127.0.0.1:{port}"),
            server,
            thread: Some(thread),
            headers,
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.unblock();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// A port nothing listens on: bind, read the number, close.
    fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    #[test]
    fn fetch_returns_the_body_and_sends_exactly_the_github_headers() {
        let fx = serve(vec![(
            "/releases/latest",
            200,
            b"{\"tag_name\":\"v9.9.9\"}",
        )]);
        let body = fetch(&format!("{}/releases/latest", fx.base)).unwrap();
        assert_eq!(body, b"{\"tag_name\":\"v9.9.9\"}");
        let headers = fx.headers.lock().unwrap().clone();
        let find = |name: &str| {
            headers
                .iter()
                .find(|(f, _)| f.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(
            find("Accept").as_deref(),
            Some("application/vnd.github+json")
        );
        assert_eq!(find("X-GitHub-Api-Version").as_deref(), Some("2022-11-28"));
        assert_eq!(
            find("User-Agent").as_deref(),
            Some(format!("vitals/{}", env!("CARGO_PKG_VERSION")).as_str())
        );
        assert!(find("Authorization").is_none());
        assert!(find("Cookie").is_none());
    }

    #[test]
    fn fetch_reports_404_and_403_by_status() {
        let fx = serve(vec![("/forbidden", 403, b"rate limited")]);
        match fetch(&format!("{}/missing", fx.base)) {
            Err(UpdateError::Http(reason)) => assert!(reason.contains("HTTP 404"), "{reason}"),
            other => panic!("expected Http(404), got {other:?}"),
        }
        match fetch(&format!("{}/forbidden", fx.base)) {
            Err(UpdateError::Http(reason)) => assert!(reason.contains("HTTP 403"), "{reason}"),
            other => panic!("expected Http(403), got {other:?}"),
        }
    }

    #[test]
    fn fetch_reports_a_refused_connection() {
        let url = format!("http://127.0.0.1:{}/releases/latest", closed_port());
        match fetch(&url) {
            Err(UpdateError::Http(reason)) => assert!(reason.contains(&url), "{reason}"),
            other => panic!("expected Http(..), got {other:?}"),
        }
    }

    #[test]
    fn fetch_rejects_a_string_that_is_not_a_url() {
        assert!(matches!(
            fetch("not a url at all"),
            Err(UpdateError::Http(_))
        ));
    }

    #[test]
    fn download_writes_the_file_named_after_the_url() {
        let fx = serve(vec![("/Vitals-0.2.0-arm64.tar.gz", 200, b"tarball bytes")]);
        let dir = tempfile::tempdir().unwrap();
        let path = download(
            &format!("{}/Vitals-0.2.0-arm64.tar.gz", fx.base),
            dir.path(),
            1024,
        )
        .unwrap();
        assert_eq!(path, dir.path().join("Vitals-0.2.0-arm64.tar.gz"));
        assert_eq!(std::fs::read(&path).unwrap(), b"tarball bytes");
    }

    /// (I3) `download` is the one link that really goes to GitHub's
    /// redirect-to-storage route in production; it must not carry the
    /// GitHub REST API headers `fetch` sends.
    #[test]
    fn download_sends_only_user_agent_and_a_plain_accept_header() {
        let fx = serve(vec![("/Vitals-0.2.0-arm64.tar.gz", 200, b"tarball bytes")]);
        let dir = tempfile::tempdir().unwrap();
        download(
            &format!("{}/Vitals-0.2.0-arm64.tar.gz", fx.base),
            dir.path(),
            1024,
        )
        .unwrap();
        let headers = fx.headers.lock().unwrap().clone();
        let find = |name: &str| {
            headers
                .iter()
                .find(|(f, _)| f.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(find("Accept").as_deref(), Some("application/octet-stream"));
        assert_eq!(
            find("User-Agent").as_deref(),
            Some(format!("vitals/{}", env!("CARGO_PKG_VERSION")).as_str())
        );
        assert!(find("X-GitHub-Api-Version").is_none());
    }

    #[test]
    fn download_of_a_404_leaves_no_file() {
        let fx = serve(vec![]);
        let dir = tempfile::tempdir().unwrap();
        let result = download(&format!("{}/SHA256SUMS", fx.base), dir.path(), 1024);
        assert!(matches!(result, Err(UpdateError::Http(_))), "{result:?}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn download_over_the_limit_is_refused_and_leaves_no_file() {
        // The fixture declares its Content-Length, so this is refused at
        // the response, before the body is read.
        let fx = serve(vec![(
            "/big.tar.gz",
            200,
            b"0123456789abcdef0123456789abcdef",
        )]);
        let dir = tempfile::tempdir().unwrap();
        let result = download(&format!("{}/big.tar.gz", fx.base), dir.path(), 16);
        match result {
            Err(UpdateError::Http(reason)) => {
                assert!(reason.contains("limit"), "{reason}")
            }
            other => panic!("expected Http(limit), got {other:?}"),
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn download_at_exactly_the_limit_is_accepted() {
        let fx = serve(vec![("/exact.tar.gz", 200, b"0123456789abcdef")]);
        let dir = tempfile::tempdir().unwrap();
        let path = download(&format!("{}/exact.tar.gz", fx.base), dir.path(), 16).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"0123456789abcdef");
    }

    #[test]
    fn an_undeclared_length_is_still_capped_while_streaming() {
        // No Content-Length to check up front (HTTP/1.0, body ends at
        // close): the per-chunk count is the only bound, and it must
        // refuse the transfer rather than keep what arrived.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut c, _)) = listener.accept() {
                let mut scratch = [0u8; 1024];
                let _ = c.read(&mut scratch);
                let _ = c.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
                let _ = c.write_all(&[b'x'; 4096]);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let result = download(
            &format!("http://127.0.0.1:{port}/streamed.tar.gz"),
            dir.path(),
            1024,
        );
        match result {
            Err(UpdateError::Http(reason)) => {
                assert!(reason.contains("limit"), "{reason}")
            }
            other => panic!("expected Http(limit), got {other:?}"),
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn fetch_over_the_limit_is_refused() {
        let fx = serve(vec![(
            "/releases/latest",
            200,
            b"0123456789abcdef0123456789abcdef",
        )]);
        match fetch_capped(&format!("{}/releases/latest", fx.base), 16) {
            Err(UpdateError::Http(reason)) => {
                assert!(reason.contains("limit"), "{reason}")
            }
            other => panic!("expected Http(limit), got {other:?}"),
        }
    }
}
