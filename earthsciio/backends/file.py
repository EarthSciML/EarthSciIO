"""The active ``file`` transport — a local copy into the cache.

Registered under scheme ``file`` (``spec/registries.md`` §1). It resolves a
``file://`` URL to a local path — expanding ``${EARTHSCIDATADIR}`` first (the
``nei2016`` mirror pattern, ``spec/cache-format.md`` §5) — and copies it into the
staging path. ``file://`` has no conditional-GET or auth semantics, so those
arguments are accepted (for interface conformance) and ignored; the result is
always :data:`~earthsciio.transport.DOWNLOADED` with no validators.

This is what lets a pre-populated local mirror — or the conformance corpus —
feed the cache with exactly the same code path as a network fetch.
"""

from __future__ import annotations

import os
import shutil
import stat
from typing import Any

from ..errors import TransportError
from ..transport import DOWNLOADED, FetchResult, file_url_to_path

__all__ = ["FileTransport"]


class FileTransport:
    """Copy a ``file://`` source (or bare path) into the staging file."""

    NAME = "file"
    SCHEMES = ("file",)

    def schemes(self) -> list[str]:
        return list(self.SCHEMES)

    def fetch(
        self,
        resolved_url: str,
        dest: Any,
        conditional: dict[str, Any] | None = None,
        auth: Any | None = None,
    ) -> FetchResult:
        src = file_url_to_path(resolved_url)
        # Only "no such file" (or something that is not a regular file) is a
        # definitive absence. A path that cannot be examined (no permission, a
        # path component that is not a directory, an I/O error) is a read
        # failure of unknown outcome: a probing consumer such as a zarr store
        # must not read it as "absent" and fill the chunk (esm-spec §8.2.1).
        try:
            st = os.stat(src)
        except FileNotFoundError:
            st = None
        except OSError as exc:
            raise TransportError(
                f"file transport: cannot read source {src} (from {resolved_url}): {exc}"
            ) from exc
        if st is None or not stat.S_ISREG(st.st_mode):
            raise TransportError(
                f"file transport: source not found: {src} (from {resolved_url})",
                not_found=True,
            )
        try:
            shutil.copyfile(src, os.fspath(dest))
        except OSError as exc:
            raise TransportError(f"file copy failed {src} -> {dest}: {exc}") from exc
        return FetchResult(
            DOWNLOADED,
            etag=None,
            last_modified=None,
            bytes_written=os.path.getsize(dest),
        )
