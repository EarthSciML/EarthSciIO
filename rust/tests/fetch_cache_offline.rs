//! Fetch → cache → offline re-read (acceptance criterion 1), over both the
//! `file` and `http` transports. The HTTP path uses a hermetic localhost mock
//! server (no external network), exercising GET, conditional GET, and `304 Not
//! Modified` reuse.

// Native-only: this tier drives the cache, the transports and the format
// readers, none of which exist on wasm32 (see the crate's module docs).
#![cfg(not(target_arch = "wasm32"))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use earthsciio::auth::StaticHeaderAuth;
use earthsciio::{cache_key, Cache, FetchRequest, Temporal};

// --- file transport ---------------------------------------------------------

#[test]
fn file_fetch_caches_then_reads_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_root = tmp.path().join("cache");

    // A local "source" file the file:// transport will copy into the cache.
    let src = tmp.path().join("source.nc");
    let body = b"NETCDF-ish bytes for the file transport test".to_vec();
    std::fs::write(&src, &body).unwrap();
    let url = format!("file://{}", src.display());

    // Online fetch: copies the file into the content-addressed cache.
    let online = Cache::builder()
        .data_dir(&cache_root)
        .offline(false)
        .build()
        .unwrap();
    let blob = online
        .fetch(&FetchRequest::new(&url).loader("nei2016"))
        .unwrap();

    assert_eq!(blob.key, cache_key(&url));
    assert_eq!(std::fs::read(&blob.path).unwrap(), body);
    assert_eq!(blob.manifest.bytes, body.len() as u64);
    assert_eq!(blob.manifest.sha256_content, earthsciio::sha256_hex(&body));
    assert_eq!(blob.manifest.url, url);
    assert_eq!(blob.manifest.source_loader.as_deref(), Some("nei2016"));

    // The blob lives under the v1 fan-out, with the URL-derived debug extension.
    let key = blob.key.clone();
    let expected = cache_root
        .join("v1")
        .join("blobs")
        .join(&key[..2])
        .join(format!("{key}.nc"));
    assert_eq!(blob.path, expected);

    // A second online fetch is a hit and returns the identical blob.
    let again = online.fetch(&FetchRequest::new(&url)).unwrap();
    assert_eq!(again.path, blob.path);

    // Offline re-read against the same root resolves purely from disk.
    let offline = Cache::builder()
        .data_dir(&cache_root)
        .offline(true)
        .build()
        .unwrap();
    let read = offline.fetch(&FetchRequest::new(&url)).unwrap();
    assert_eq!(std::fs::read(&read.path).unwrap(), body);

    // Offline miss for an unknown URL raises CacheMiss.
    let miss = offline
        .fetch(&FetchRequest::new("file:///does/not/exist.nc"))
        .unwrap_err();
    assert!(miss.is_cache_miss());
}

#[test]
fn rust_refreshes_a_legacy_blob_without_a_manifest_in_place() {
    use earthsciio::store::{LocalStore, Store};

    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("data.nc");
    std::fs::write(&source, b"new bytes").unwrap();
    let url = format!("file://{}", source.display());
    let key = cache_key(&url);
    let store = LocalStore::new(tmp.path());
    // Simulate a writer interrupted after publishing the blob.
    let legacy = {
        let _lock = store.lock(&key).unwrap();
        let staged = store.new_staging().unwrap();
        std::fs::write(staged.path(), b"old bytes").unwrap();
        store.commit_blob(&key, staged, "bin").unwrap()
    };

    let online = Cache::builder()
        .data_dir(tmp.path())
        .offline(false)
        .build()
        .unwrap();
    let refreshed = online.fetch(&FetchRequest::new(&url)).unwrap();

    // Julia can already hold this path from an unverified offline read.
    assert_eq!(std::fs::read(&legacy).unwrap(), b"new bytes");
    assert_eq!(refreshed.path, legacy);
    assert!(!legacy.with_extension("nc").exists());
    assert_eq!(store.get_meta(&key).unwrap(), Some(refreshed.manifest));
}

#[test]
fn failed_legacy_cleanup_keeps_the_prior_blob_and_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("data.nc");
    std::fs::write(&source, b"old").unwrap();
    let url = format!("file://{}", source.display());
    let req = FetchRequest::new(&url);
    let online = Cache::builder()
        .data_dir(tmp.path())
        .offline(false)
        .revalidate_file_sources(true)
        .build()
        .unwrap();
    let old = online.fetch(&req).unwrap();

    // Roll back both the canonical replacement and an earlier legacy removal.
    let held = old.path.with_extension("bin");
    std::fs::copy(&old.path, &held).unwrap();
    let legacy = old.path.with_extension("zz");
    std::fs::create_dir(&legacy).unwrap();
    std::fs::write(&source, b"new").unwrap();
    let err = online.fetch(&req).unwrap_err();
    assert!(matches!(err, earthsciio::Error::Io { path: Some(path), .. } if path == legacy));

    let offline = Cache::builder()
        .data_dir(tmp.path())
        .offline(true)
        .verify_on_read(true)
        .build()
        .unwrap();
    let retained = offline.fetch(&req).unwrap();
    assert_eq!(retained.path, old.path);
    assert_eq!(retained.manifest, old.manifest);
    assert_eq!(std::fs::read(retained.path).unwrap(), b"old");
    assert_eq!(std::fs::read(held).unwrap(), b"old");
}

#[test]
#[ignore = "requires the Julia environment prepared by cross-language CI"]
fn julia_then_rust_refresh_keeps_legacy_path() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("data.nc");
    let url = format!("file://{}", source.display());
    let req = FetchRequest::new(&url);
    let online = Cache::builder()
        .data_dir(tmp.path())
        .offline(false)
        .revalidate_file_sources(true)
        .build()
        .unwrap();

    std::fs::write(&source, b"old").unwrap();
    let julia_project = std::env::var_os("ESIO_JULIA_ENV").expect("set ESIO_JULIA_ENV");
    let julia = std::process::Command::new("julia")
        .env("JULIA_PROJECT", julia_project)
        .args([
            "--startup-file=no",
            "-e",
            r#"
                using EarthSciIO
                root, source, url = ARGS
                store = LocalStore(root)
                online = Cache(store; offline = false, revalidate_file = true)
                old = fetch_blob(online, url)
                legacy = splitext(old.path)[1] * ".bin"
                mv(old.path, legacy)
                write(source, "Julia refresh")
                @assert fetch_blob(online, url).status == :downloaded
                offline = Cache(store; offline = true, verify = true)
                held = fetch_blob(offline, url).path
                @assert held == legacy
                print(held)
            "#,
            "--",
        ])
        .arg(tmp.path())
        .arg(&source)
        .arg(&url)
        .output()
        .unwrap();
    assert!(
        julia.status.success(),
        "{}",
        String::from_utf8_lossy(&julia.stderr)
    );
    let held = std::path::PathBuf::from(String::from_utf8(julia.stdout).unwrap());
    assert_eq!(std::fs::read(&held).unwrap(), b"Julia refresh");

    std::fs::write(&source, b"later Rust refresh").unwrap();
    let refreshed = online.fetch(&req).unwrap();
    assert_eq!(std::fs::read(&held).unwrap(), b"later Rust refresh");
    assert_eq!(refreshed.path, held);
    assert!(!held.with_extension("nc").exists());
    let offline = Cache::builder()
        .data_dir(tmp.path())
        .offline(true)
        .verify_on_read(true)
        .build()
        .unwrap();
    assert_eq!(offline.fetch(&req).unwrap().manifest, refreshed.manifest);
}

// --- http transport (hermetic localhost mock) -------------------------------

/// A tiny HTTP/1.1 server: serves `body` with a fixed `ETag` on a normal GET,
/// and `304 Not Modified` when the request carries a matching `If-None-Match`.
/// Counts full 200s and 304s so the test can prove the conditional-GET path.
struct MockServer {
    port: u16,
    gets: Arc<AtomicUsize>,
    not_modified: Arc<AtomicUsize>,
    /// The header block of every request received (for assertions).
    requests: Arc<Mutex<Vec<String>>>,
    redirect_to_b: Arc<AtomicBool>,
}

fn spawn_mock_server(body: Vec<u8>, etag: &'static str) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let gets = Arc::new(AtomicUsize::new(0));
    let not_modified = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let redirect_to_b = Arc::new(AtomicBool::new(false));
    let (g, nm, rq) = (gets.clone(), not_modified.clone(), requests.clone());
    let target = redirect_to_b.clone();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            handle_conn(
                stream,
                &body,
                etag,
                &g,
                &nm,
                &rq,
                target.load(Ordering::SeqCst),
            );
        }
    });

    MockServer {
        port,
        gets,
        not_modified,
        requests,
        redirect_to_b,
    }
}

fn handle_conn(
    mut stream: TcpStream,
    body: &[u8],
    etag: &str,
    gets: &AtomicUsize,
    not_modified: &AtomicUsize,
    requests: &Mutex<Vec<String>>,
    redirect_to_b: bool,
) {
    // Read request headers (until the blank line).
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let req = String::from_utf8_lossy(&buf);
    requests.lock().unwrap().push(req.to_string());
    if req.starts_with("GET /mirror ") {
        let target = if redirect_to_b { "/b" } else { "/a" };
        let response = format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = stream.write_all(response.as_bytes());
        return;
    }
    let body = if req.starts_with("GET /b ") {
        b"replacement"
    } else {
        body
    };
    let if_none_match = req.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("if-none-match")
            .then(|| value.trim().to_string())
    });

    if if_none_match.as_deref() == Some(etag) {
        not_modified.fetch_add(1, Ordering::SeqCst);
        let resp =
            format!("HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nConnection: close\r\n\r\n");
        let _ = stream.write_all(resp.as_bytes());
    } else {
        gets.fetch_add(1, Ordering::SeqCst);
        let mut resp = format!(
            "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        resp.extend_from_slice(body);
        let _ = stream.write_all(&resp);
    }
    let _ = stream.flush();
}

#[test]
fn http_fetch_conditional_get_and_offline_reuse() {
    let body = b"the quick brown fox jumps over the lazy dog\n".repeat(8);
    let etag = "\"era5-v1\"";
    let server = spawn_mock_server(body.clone(), etag);
    let url = format!("http://127.0.0.1:{}/era5/20181108.nc", server.port);

    // ERA5's current period is still filling in, so the loader declares it
    // `Incomplete`. That declaration is what puts revalidation in play at all:
    // a source with NO `temporal` is a declared-immutable one, and an immutable
    // source is a hit on the spot rather than a conditional GET (validate.rs
    // rule 2 above rule 3, spec/cache-format.md §4). Step 3 covers that case.
    let ttl = Duration::from_secs(3600);

    let tmp = tempfile::tempdir().unwrap();
    let cache_root = tmp.path().join("cache");
    let online = Cache::builder()
        .data_dir(&cache_root)
        .offline(false)
        .build()
        .unwrap();

    // 1) First fetch downloads (one 200) and records the ETag in the manifest.
    let blob = online
        .fetch(
            &FetchRequest::new(&url)
                .loader("era5")
                .temporal(Temporal::Incomplete { ttl }),
        )
        .unwrap();
    assert_eq!(std::fs::read(&blob.path).unwrap(), body);
    assert_eq!(blob.manifest.bytes, body.len() as u64);
    assert_eq!(blob.manifest.etag.as_deref(), Some(etag));
    assert_eq!(blob.manifest.sha256_content, earthsciio::sha256_hex(&body));
    assert_eq!(server.gets.load(Ordering::SeqCst), 1);
    assert_eq!(server.not_modified.load(Ordering::SeqCst), 0);

    // 2) Second fetch revalidates with If-None-Match and gets a 304 — the blob
    //    is reused, NOT re-downloaded (gets stays 1; one 304 recorded). The
    //    blob is still inside its TTL, so this also pins the other half of the
    //    ordering: a stored validator outranks the TTL heuristic.
    let blob2 = online
        .fetch(
            &FetchRequest::new(&url)
                .loader("era5")
                .temporal(Temporal::Incomplete { ttl }),
        )
        .unwrap();
    assert_eq!(blob2.path, blob.path);
    assert_eq!(std::fs::read(&blob2.path).unwrap(), body);
    assert_eq!(
        server.gets.load(Ordering::SeqCst),
        1,
        "must not re-download on 304"
    );
    assert_eq!(
        server.not_modified.load(Ordering::SeqCst),
        1,
        "must take the conditional-GET path"
    );

    // 3) The same URL fetched with no temporal declaration is immutable, and an
    //    immutable source is served straight from disk: no download and not
    //    even a conditional GET, whose answer is known in advance. The counters
    //    below are the integration-tier guard for that ordering — a stored ETag
    //    is present here, which is exactly the case that used to force a
    //    round-trip on every warm hit.
    let immutable = online
        .fetch(&FetchRequest::new(&url).loader("era5"))
        .unwrap();
    assert_eq!(immutable.path, blob.path);
    assert_eq!(std::fs::read(&immutable.path).unwrap(), body);
    assert_eq!(
        server.gets.load(Ordering::SeqCst),
        1,
        "an immutable source must not re-download"
    );
    assert_eq!(
        server.not_modified.load(Ordering::SeqCst),
        1,
        "an immutable source must not revalidate either"
    );

    // 4) Offline re-read resolves purely from disk — no socket at all.
    let offline = Cache::builder()
        .data_dir(&cache_root)
        .offline(true)
        .build()
        .unwrap();
    let read = offline.fetch(&FetchRequest::new(&url)).unwrap();
    assert_eq!(std::fs::read(&read.path).unwrap(), body);
    assert_eq!(server.gets.load(Ordering::SeqCst), 1);
    assert_eq!(server.not_modified.load(Ordering::SeqCst), 1);
}

// --- mirror failover --------------------------------------------------------

#[test]
fn mirror_failover_falls_through_to_a_working_source() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_root = tmp.path().join("cache");
    let body = b"bytes-served-by-the-mirror".to_vec();
    let good = tmp.path().join("mirror.nc");
    std::fs::write(&good, &body).unwrap();

    let primary = "file:///no/such/primary.nc";
    let mirror = format!("file://{}", good.display());
    let mirrors = [mirror.as_str()];

    let cache = Cache::builder()
        .data_dir(&cache_root)
        .offline(false)
        .build()
        .unwrap();
    let blob = cache
        .fetch(&FetchRequest::new(primary).mirrors(&mirrors))
        .unwrap();

    // Bytes came from the mirror, but the cache identity is the canonical primary.
    assert_eq!(std::fs::read(&blob.path).unwrap(), body);
    assert_eq!(blob.key, cache_key(primary));
    assert_eq!(blob.manifest.url, primary);

    // It is now resolvable offline by the *primary* URL.
    let offline = Cache::builder()
        .data_dir(&cache_root)
        .offline(true)
        .build()
        .unwrap();
    assert!(offline.fetch(&FetchRequest::new(primary)).is_ok());

    // With no working source at all, every-source-failed is surfaced.
    let err = cache
        .fetch(&FetchRequest::new("file:///no/such/x.nc").mirrors(&["file:///also/missing.nc"]))
        .unwrap_err();
    assert!(
        matches!(err, earthsciio::Error::AllMirrorsFailed { .. }),
        "got {err}"
    );
}

#[test]
fn failover_fetches_a_mirror_without_another_mirrors_validator() {
    // Independent origins can use the same ETag for different bodies.
    let mirror_a = serve_once(
        b"HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: 6\r\nConnection: close\r\n\r\nfrom A",
        || {},
    );
    let b = spawn_mock_server(b"from B".to_vec(), "\"v1\"");
    let mirror_b = format!("http://127.0.0.1:{}/x.bin", b.port);
    let tmp = tempfile::tempdir().unwrap();
    let canonical = format!("file://{}/missing.nc", tmp.path().display());
    let cache = Cache::builder()
        .data_dir(tmp.path())
        .offline(false)
        .build()
        .unwrap();
    let mirrors = [mirror_a.as_str(), mirror_b.as_str()];
    let request = FetchRequest::new(&canonical).mirrors(&mirrors);
    let first = cache.fetch(&request).unwrap();
    assert_eq!(std::fs::read(first.path).unwrap(), b"from A");
    let second = cache.fetch(&request).unwrap();
    assert_eq!(std::fs::read(&second.path).unwrap(), b"from B");
    assert_eq!(
        second.manifest.validator_url_sha256,
        Some(cache_key(&format!(
            "earthsciio-validator-url-v1:{mirror_b}"
        )))
    );
    let third = cache.fetch(&request).unwrap();
    assert_eq!(std::fs::read(&third.path).unwrap(), b"from B");
    assert_eq!(b.gets.load(Ordering::SeqCst), 1);
    assert_eq!(b.not_modified.load(Ordering::SeqCst), 1);
}

#[test]
fn redirect_validators_follow_the_serving_url() {
    use earthsciio::store::{LocalStore, Store};
    use earthsciio::transport::HttpTransport;

    let server = spawn_mock_server(b"original".to_vec(), "\"v1\"");
    let root = tempfile::tempdir().unwrap();
    let canonical = format!("file://{}/missing.nc", root.path().display());
    let mirror = format!("http://127.0.0.1:{}/mirror", server.port);
    let mirrors = [mirror.as_str()];
    let req = FetchRequest::new(&canonical).mirrors(&mirrors);
    let cache = Cache::builder()
        .data_dir(root.path())
        .offline(false)
        .register_transport(Arc::new(
            HttpTransport::with_client_builder(
                reqwest::blocking::Client::builder().user_agent("scoped-redirect-test"),
            )
            .unwrap(),
        ))
        .build()
        .unwrap();

    let first = cache.fetch(&req).unwrap();
    assert_eq!(std::fs::read(first.path).unwrap(), b"original");
    cache.fetch(&req).unwrap();
    assert_eq!(server.not_modified.load(Ordering::SeqCst), 1);

    server.redirect_to_b.store(true, Ordering::SeqCst);
    let retargeted = cache.fetch(&req).unwrap();
    assert_eq!(std::fs::read(retargeted.path).unwrap(), b"replacement");
    cache.fetch(&req).unwrap();
    assert_eq!(server.not_modified.load(Ordering::SeqCst), 2);

    let mut legacy = retargeted.manifest;
    legacy.validator_url_sha256 = Some(cache_key(&mirror));
    LocalStore::new(root.path())
        .put_meta(&retargeted.key, &legacy)
        .unwrap();
    cache.fetch(&req).unwrap();
    assert_eq!(server.gets.load(Ordering::SeqCst), 3);

    let requests = server.requests.lock().unwrap();
    assert!(requests
        .iter()
        .all(|request| request.contains("scoped-redirect-test")));
    let conditional_paths: Vec<_> = requests
        .iter()
        .filter(|request| request.to_ascii_lowercase().contains("if-none-match:"))
        .map(|request| request.split_whitespace().nth(1).unwrap())
        .collect();
    assert_eq!(conditional_paths, ["/a", "/b"]);
}

#[test]
fn mirror_refresh_removes_legacy_suffix_alongside_canonical_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("data.nc");
    std::fs::write(&source, b"legacy").unwrap();
    let canonical = format!("file://{}", source.display());
    let cache = Cache::builder()
        .data_dir(tmp.path())
        .offline(false)
        .build()
        .unwrap();
    let old = cache.fetch(&FetchRequest::new(&canonical)).unwrap();
    let legacy = old.path.with_extension("bin");
    std::fs::copy(&old.path, &legacy).unwrap();
    std::fs::remove_file(source).unwrap();

    let server = spawn_mock_server(b"current".to_vec(), "\"v1\"");
    let mirror = format!("http://127.0.0.1:{}/data.bin", server.port);
    let mirrors = [mirror.as_str()];
    let req = FetchRequest::new(&canonical).mirrors(&mirrors);
    cache.fetch(&req).unwrap();
    let reused = cache.fetch(&req).unwrap();
    assert_eq!(server.not_modified.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(reused.path).unwrap(), b"current");
    assert!(!legacy.exists());
}

#[test]
fn mirror_304_verifies_cached_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let canonical = format!("file://{}/missing.nc", tmp.path().display());
    let server = spawn_mock_server(b"current".to_vec(), "\"v1\"");
    let mirror = format!("http://127.0.0.1:{}/data.nc", server.port);
    let mirrors = [mirror.as_str()];
    let req = FetchRequest::new(&canonical).mirrors(&mirrors);
    let cache = Cache::builder()
        .data_dir(tmp.path())
        .offline(false)
        .verify_on_read(true)
        .build()
        .unwrap();
    let first = cache.fetch(&req).unwrap();
    std::fs::write(first.path, b"corrupt").unwrap();

    let err = cache.fetch(&req).unwrap_err();
    assert!(matches!(err, earthsciio::Error::Integrity { .. }));
    assert_eq!(server.not_modified.load(Ordering::SeqCst), 1);
}

fn serve_once(reply: &'static [u8], before_reply: impl FnOnce() + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = BufReader::new(&mut stream);
        let mut line = String::new();
        while request.read_line(&mut line).unwrap() != 0 && line != "\r\n" {
            line.clear();
        }
        before_reply();
        stream.write_all(reply).unwrap();
    });
    format!("http://{addr}/x.nc")
}

#[test]
fn missing_staging_directory_does_not_record_source_absence() {
    let tmp = tempfile::tempdir().unwrap();
    let staging = tmp.path().join("v1/tmp");
    let url = serve_once(
        b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx",
        move || {
            std::fs::remove_dir_all(staging).unwrap();
        },
    );
    let cache = Cache::builder()
        .data_dir(tmp.path())
        .offline(false)
        .build()
        .unwrap();
    let request = FetchRequest::new(&url).record_absence(true);
    let err = cache.fetch(&request).unwrap_err();
    assert!(!tmp.path().join("v1/tmp").exists());
    assert!(!err.is_not_found(), "the origin returned 200: {err}");
    assert!(cache
        .store()
        .get_absent(&cache_key(&url))
        .unwrap()
        .is_none());
}

#[test]
fn absence_markers_omit_signed_mirror_urls() {
    let tmp = tempfile::tempdir().unwrap();
    let canonical = format!("file://{}/missing.nc", tmp.path().display());
    let url = serve_once(
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        || {},
    );
    let mirror = format!("{url}?signature=synthetic-secret");
    let cache = Cache::builder()
        .data_dir(tmp.path())
        .offline(false)
        .build()
        .unwrap();
    let mirrors = [mirror.as_str()];
    let request = FetchRequest::new(&canonical)
        .mirrors(&mirrors)
        .record_absence(true);
    assert!(cache.fetch(&request).unwrap_err().is_not_found());
    let marker = cache
        .store()
        .get_absent(&cache_key(&canonical))
        .unwrap()
        .unwrap();
    assert_eq!(marker.url, canonical);
    assert!(!marker.reason.contains("synthetic-secret"));
}

/// Accept one request on a fresh port, record its head, and reply.
fn record_once(reply: String) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut head = String::new();
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() != 0 && line != "\r\n" {
            head.push_str(&line);
            line.clear();
        }
        stream.write_all(reply.as_bytes()).unwrap();
        head
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn cross_origin_redirects_never_send_the_signed_url_as_referer() {
    use earthsciio::transport::HttpTransport;

    let (target, target_head) =
        record_once("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndata".to_string());
    let (origin, _) = record_once(format!(
        "HTTP/1.1 302 Found\r\nLocation: {target}/data.nc\r\nContent-Length: 0\r\n\r\n"
    ));
    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::builder()
        .data_dir(tmp.path())
        .offline(false)
        .register_transport(Arc::new(
            HttpTransport::with_client_builder(reqwest::blocking::Client::builder().referer(false))
                .unwrap(),
        ))
        .build()
        .unwrap();
    let url = format!("{origin}/data.nc?signature=synthetic-secret");
    let blob = cache.fetch(&FetchRequest::new(&url)).unwrap();
    assert_eq!(std::fs::read(blob.path).unwrap(), b"data");
    let head = target_head.join().unwrap().to_ascii_lowercase();
    assert!(!head.contains("referer:"), "{head}");
    assert!(!head.contains("synthetic-secret"), "{head}");
}

// --- auth seam through the http transport -----------------------------------

#[test]
fn auth_seam_attaches_headers_through_the_http_transport() {
    let body = b"authenticated-bytes".to_vec();
    let server = spawn_mock_server(body.clone(), "\"auth-v1\"");
    let url = format!("http://127.0.0.1:{}/cds/file.nc", server.port);

    let tmp = tempfile::tempdir().unwrap();
    let cache = Cache::builder()
        .data_dir(tmp.path().join("cache"))
        .offline(false)
        .register_auth(Arc::new(StaticHeaderAuth::bearer(
            "cds",
            "secret-cds-token",
        )))
        .build()
        .unwrap();

    let blob = cache
        .fetch(&FetchRequest::new(&url).loader("era5").auth_realm("cds"))
        .unwrap();
    assert_eq!(std::fs::read(&blob.path).unwrap(), body);
    // The realm is recorded in the manifest; the credential is NOT — only the
    // request headers carried it.
    assert_eq!(blob.manifest.auth_realm.as_deref(), Some("cds"));

    let seen = server.requests.lock().unwrap();
    let joined = seen.join("\n").to_ascii_lowercase();
    assert!(
        joined.contains("authorization:"),
        "auth header missing: {seen:?}"
    );
    assert!(
        joined.contains("bearer secret-cds-token"),
        "token not sent: {seen:?}"
    );

    // A request under an unregistered realm is a clean error (fresh URL ⇒ a
    // real fetch attempt that resolves auth first).
    let other = format!("http://127.0.0.1:{}/cds/other.nc", server.port);
    let err = cache
        .fetch(&FetchRequest::new(&other).auth_realm("unregistered"))
        .unwrap_err();
    assert!(
        matches!(err, earthsciio::Error::MissingAuth { .. }),
        "got {err}"
    );
}
