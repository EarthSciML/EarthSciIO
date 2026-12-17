"""The active ``http``/``https`` transport — GET + conditional GET.

Registered under schemes ``http`` and ``https`` (``spec/registries.md`` §1). A
fetch is a streaming GET into the staging path; when the cache supplies stored
validators it sends ``If-None-Match`` / ``If-Modified-Since`` and treats a
``304 Not Modified`` as a successful revalidation (reuse the cached blob). The
auth resolver, when present, contributes request headers — credentials live only
in the request, never in the cache.

``requests`` is imported lazily inside :meth:`fetch` so that importing
EarthSciIO — and every offline path, where no transport is ever constructed —
has no hard dependency on it.
"""

from __future__ import annotations

from typing import Any

from ..cachekey import validator_url_key
from ..errors import TransportError
from ..transport import DOWNLOADED, NOT_MODIFIED, FetchResult

__all__ = ["HttpTransport"]

_USER_AGENT = "earthsciio/python"
_CHUNK = 1 << 16
#: (connect, read) timeouts in seconds — a wedged server must not hang a fetch.
_TIMEOUT = (10, 300)


class HttpTransport:
    """Streaming HTTP(S) GET with conditional revalidation."""

    NAME = "http"
    SCHEMES = ("http", "https")
    scopes_validators = True

    def schemes(self) -> list[str]:
        return list(self.SCHEMES)

    def fetch(
        self,
        resolved_url: str,
        dest: Any,
        conditional: dict[str, Any] | None = None,
        auth: Any | None = None,
    ) -> FetchResult:
        import requests  # lazy: offline never reaches here

        headers: dict[str, str] = {"User-Agent": _USER_AGENT}
        if auth is not None:
            for name, value in auth.headers():
                headers[name] = value

        cond = conditional or {}
        validators = {
            name: value
            for name, value in (
                ("If-None-Match", cond.get("etag")),
                ("If-Modified-Since", cond.get("last_modified")),
            )
            if value
        }
        scope = cond.get("validator_url_sha256")

        class ScopedSession(requests.Session):
            def send(self, request, **kwargs):
                # Requests copies the previous headers before following a redirect.
                for name in validators:
                    request.headers.pop(name, None)
                if validators and validator_url_key(request.url) == scope:
                    request.headers.update(validators)
                return super().send(request, **kwargs)

        try:
            if validators and scope is None:  # direct transport callers
                scope = validator_url_key(requests.Request("GET", resolved_url).prepare().url)
            with ScopedSession() as session:
                resp = session.get(resolved_url, headers=headers, stream=True, timeout=_TIMEOUT)
        except requests.RequestException as exc:
            raise TransportError(f"http GET failed for {resolved_url}: {exc}") from exc

        try:
            fingerprint = validator_url_key(resp.request.url)
            if resp.status_code == 304:
                if not validators or fingerprint != scope:
                    raise TransportError(
                        f"304 Not Modified on an unconditional request: {resolved_url}"
                    )
                # Reuse the validators we sent (the response may omit them).
                return FetchResult(
                    NOT_MODIFIED,
                    etag=resp.headers.get("ETag") or cond.get("etag"),
                    last_modified=resp.headers.get("Last-Modified") or cond.get("last_modified"),
                    bytes_written=0,
                    validator_url_sha256=fingerprint,
                )
            if resp.status_code != 200:
                # 404/410 are a DEFINITIVE absence: the store answered, and the
                # answer is "no such key". Everything else (timeout, 5xx, 403)
                # leaves existence UNKNOWN and must stay a hard error — see
                # TransportError.not_found.
                raise TransportError(
                    f"http GET returned {resp.status_code} for {resolved_url}",
                    status=resp.status_code,
                    not_found=resp.status_code in (404, 410),
                )
            # Capture validators from the response *before* consuming the body.
            etag = resp.headers.get("ETag")
            last_modified = resp.headers.get("Last-Modified")
            written = 0
            with open(dest, "wb") as fh:
                for chunk in resp.iter_content(chunk_size=_CHUNK):
                    if chunk:
                        fh.write(chunk)
                        written += len(chunk)
            return FetchResult(
                DOWNLOADED,
                etag=etag,
                last_modified=last_modified,
                bytes_written=written,
                validator_url_sha256=fingerprint,
            )
        finally:
            resp.close()
