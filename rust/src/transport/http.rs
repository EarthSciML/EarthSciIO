//! The `http` transport: GET + conditional GET over HTTP(S) via reqwest
//! (`spec/registries.md` §1). Mirror failover is the caller's job (the cache),
//! so this transport handles exactly one URL.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, ClientBuilder, Response};
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, COOKIE, ETAG, IF_MODIFIED_SINCE,
    IF_NONE_MATCH, LAST_MODIFIED, LOCATION, PROXY_AUTHORIZATION, REFERER, WWW_AUTHENTICATE,
};
use reqwest::{redirect::Policy, StatusCode, Url};

use super::{
    conditional_for_url, env_secs, Conditional, FetchResult, FetchStatus, ScopedFetch, Transport,
};
use crate::auth::AuthResolver;
use crate::error::{Error, Result};
use crate::key::{validator_url_key, Sha256Writer};

/// HTTP(S) transport. The `rustls-tls` / ring backend means `https` works
/// without a system OpenSSL.
pub struct HttpTransport {
    client: Client,
    manage_redirects: bool,
    timeout: Option<Duration>,
}

impl HttpTransport {
    /// Construct with a default blocking client.
    ///
    /// A stalled connection must fail rather than hang the run, but this
    /// reqwest's blocking builder has no per-read timeout, and a tight total
    /// deadline would kill slow-but-progressing large downloads (record files
    /// run 100+ MB) — reqwest's own blocking default of 30 s total did exactly
    /// that. So: 30 s to connect, a generous 600 s per request, overridable via
    /// `EARTHSCIIO_HTTP_CONNECT_TIMEOUT_SECS` /
    /// `EARTHSCIIO_HTTP_READ_TIMEOUT_SECS` (whole seconds).
    pub fn new() -> Self {
        let timeout = env_secs("EARTHSCIIO_HTTP_READ_TIMEOUT_SECS", 600);
        let mut transport = Self::with_client_builder(
            Client::builder()
                .user_agent(concat!("earthsciio/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(env_secs("EARTHSCIIO_HTTP_CONNECT_TIMEOUT_SECS", 30))
                .timeout(timeout),
        )
        .expect("default reqwest blocking client builds");
        transport.timeout = Some(timeout);
        transport
    }

    /// Construct from a caller-provided client (timeouts, proxies, …).
    /// The client controls redirects, so cache validators are disabled.
    pub fn with_client(client: Client) -> Self {
        Self {
            client,
            manage_redirects: false,
            timeout: None,
        }
    }

    /// Construct with caller settings and let this transport manage redirects
    /// so that cached validators can be sent. Pass origin-bound credentials
    /// through an auth resolver, since client default headers apply to every hop.
    /// Redirect hops never carry a generated `Referer`, whatever the builder's
    /// `referer` setting, and a resolver-supplied `Referer` is dropped at the
    /// first cross-origin hop.
    pub fn with_client_builder(builder: ClientBuilder) -> reqwest::Result<Self> {
        let client = builder.redirect(Policy::none()).build()?;
        Ok(Self {
            client,
            manage_redirects: true,
            timeout: None,
        })
    }

    fn request(
        &self,
        url: &str,
        mut headers: HeaderMap,
        validators: Option<(&str, &Conditional)>,
    ) -> Result<(Response, Conditional, Option<String>)> {
        let failure = |detail| Error::Transport {
            url: url.to_string(),
            detail,
        };
        let mut target = Url::parse(url).map_err(|e| failure(e.to_string()))?;
        let start = Instant::now();
        for redirects in 0..=10 {
            let mut request_headers = headers.clone();
            // Fingerprint before reqwest removes URL user info to build its auth header.
            let fingerprint = self
                .manage_redirects
                .then(|| validator_url_key(target.as_str()));
            let conditional = conditional_for_url(
                validators.filter(|_| self.manage_redirects),
                fingerprint.as_deref().unwrap_or_default(),
            );
            let mut sent = Conditional::default();
            for (name, value, sent_value) in [
                (IF_NONE_MATCH, &conditional.etag, &mut sent.etag),
                (
                    IF_MODIFIED_SINCE,
                    &conditional.last_modified,
                    &mut sent.last_modified,
                ),
            ] {
                if let Some(value) = value {
                    if let Ok(header) = HeaderValue::from_str(value) {
                        request_headers.insert(name, header);
                        *sent_value = Some(value.clone());
                    }
                }
            }
            let mut request = self.client.get(target.clone()).headers(request_headers);
            if let Some(timeout) = self.timeout {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Err(failure("HTTP request timed out".into()));
                }
                request = request.timeout(remaining);
            }
            let response = request.send().map_err(|e| failure(e.to_string()))?;
            if !self.manage_redirects
                || !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308)
            {
                return Ok((response, sent, fingerprint));
            }
            let Some(location) = header_string(response.headers(), &LOCATION) else {
                return Ok((response, sent, fingerprint));
            };
            let mut next = target.join(&location).map_err(|e| failure(e.to_string()))?;
            if redirects == 10 || !matches!(next.scheme(), "http" | "https") {
                return Err(failure(
                    "invalid HTTP redirect or too many redirect hops".into(),
                ));
            }
            if next.origin() != target.origin() {
                for name in [
                    AUTHORIZATION,
                    COOKIE,
                    HeaderName::from_static("cookie2"),
                    PROXY_AUTHORIZATION,
                    REFERER,
                    WWW_AUTHENTICATE,
                ] {
                    headers.remove(name);
                }
            } else if next.username().is_empty() && !target.username().is_empty() {
                // Preserve URL-based basic auth when an absolute same-origin
                // redirect omits the credentials from the initial request.
                let _ = next.set_username(target.username());
                let _ = next.set_password(target.password());
            }
            // No `Referer` is generated for a redirect hop: the previous URL
            // can carry a signed query, and a client built with
            // `referer(false)` cannot be distinguished from one without it.
            target = next;
        }
        unreachable!()
    }
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport for HttpTransport {
    fn schemes(&self) -> &'static [&'static str] {
        &["http", "https"]
    }

    fn fetch(
        &self,
        url: &str,
        dest: &Path,
        conditional: &Conditional,
        auth: Option<&dyn AuthResolver>,
    ) -> Result<FetchResult> {
        self.fetch_hashed(url, dest, conditional, auth)
            .map(|(result, _)| result)
    }

    fn fetch_hashed(
        &self,
        url: &str,
        dest: &Path,
        conditional: &Conditional,
        auth: Option<&dyn AuthResolver>,
    ) -> Result<(FetchResult, Option<String>)> {
        let fingerprint = Url::parse(url)
            .ok()
            .map(|url| validator_url_key(url.as_str()));
        let fetched = self.fetch_scoped(
            url,
            dest,
            fingerprint.as_deref().map(|scope| (scope, conditional)),
            auth,
        )?;
        Ok((fetched.result, fetched.sha_in_transit))
    }

    fn fetch_scoped(
        &self,
        url: &str,
        dest: &Path,
        validators: Option<(&str, &Conditional)>,
        auth: Option<&dyn AuthResolver>,
    ) -> Result<ScopedFetch> {
        let mut headers = HeaderMap::new();
        if let Some(resolver) = auth {
            for (name, value) in resolver.headers() {
                match (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(&value),
                ) {
                    (Ok(n), Ok(v)) => {
                        headers.insert(n, v);
                    }
                    _ => {
                        return Err(Error::Transport {
                            url: url.to_string(),
                            detail: format!("invalid auth header '{name}'"),
                        })
                    }
                }
            }
        }

        let (mut resp, conditional, fingerprint) = self.request(url, headers, validators)?;

        let status = resp.status();
        if status == StatusCode::NOT_MODIFIED {
            if conditional.is_empty() {
                return Err(Error::Transport {
                    url: url.to_string(),
                    detail: "304 Not Modified on an unconditional request".to_string(),
                });
            }
            // Cached blob is still valid; staging stays empty.
            return Ok(ScopedFetch {
                result: FetchResult {
                    status: FetchStatus::NotModified,
                    etag: conditional.etag.clone(),
                    last_modified: conditional.last_modified.clone(),
                    bytes_written: 0,
                },
                sha_in_transit: None,
                validator_url_sha256: fingerprint,
            });
        }
        if !status.is_success() {
            // 404/410 are a DEFINITIVE absence — the store answered, and the
            // answer is "no such object". Everything else (5xx, 403, a timeout)
            // leaves existence UNKNOWN and must stay a hard error.
            if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
                return Err(Error::NotFound {
                    url: url.to_string(),
                    detail: format!("HTTP {}", status.as_u16()),
                });
            }
            return Err(Error::Transport {
                url: url.to_string(),
                detail: format!("HTTP {}", status.as_u16()),
            });
        }

        // Capture validators before consuming the body.
        let etag = header_string(resp.headers(), &ETAG);
        let last_modified = header_string(resp.headers(), &LAST_MODIFIED);

        // Stream the body straight to the staging file (no full-body buffering),
        // hashing the bytes in transit so the cache commit needs no second full
        // read of the file.
        let file =
            std::fs::File::create(dest).map_err(|e| Error::io(Some(dest.to_path_buf()), e))?;
        let mut writer = Sha256Writer::new(file);
        let bytes_written = resp.copy_to(&mut writer).map_err(|e| Error::Transport {
            url: url.to_string(),
            detail: e.to_string(),
        })?;
        writer
            .flush()
            .map_err(|e| Error::io(Some(dest.to_path_buf()), e))?;
        let sha = writer.finalize();

        Ok(ScopedFetch {
            result: FetchResult {
                status: FetchStatus::Downloaded,
                etag,
                last_modified,
                bytes_written,
            },
            sha_in_transit: Some(sha),
            validator_url_sha256: fingerprint,
        })
    }
}

fn header_string(headers: &HeaderMap, name: &HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}
