"""The per-blob manifest (``meta/<key>.json``).

Schema: ``spec/schemas/manifest.schema.json``. Every cached blob has a sibling
manifest carrying its validation + provenance state. The on-disk form is written
**sorted-keys, indent 2, trailing newline** — byte-for-byte the same convention
the conformance generator uses — so a manifest written by the Python track is
identical to one the Julia/Rust tracks would write, and regenerating the corpus
never churns.

Credentials are **never** written here — only the ``auth_realm`` name.
"""

from __future__ import annotations

import datetime as _dt
import json
import re
from dataclasses import dataclass

MANIFEST_SCHEMA_TAG = "earthsciio/manifest/v1"


@dataclass
class Manifest:
    """In-memory view of ``meta/<key>.json`` (see the schema for field meanings)."""

    url: str
    sha256_content: str
    bytes: int
    fetched_at: str
    etag: str | None = None
    last_modified: str | None = None
    source_loader: str | None = None
    auth_realm: str | None = None
    schema: str = MANIFEST_SCHEMA_TAG
    validator_url_sha256: str | None = None

    def to_dict(self) -> dict:
        """The nine base fields, plus validator provenance when known."""
        obj = {
            "schema": self.schema,
            "url": self.url,
            "etag": self.etag,
            "last_modified": self.last_modified,
            "sha256_content": self.sha256_content,
            "bytes": self.bytes,
            "fetched_at": self.fetched_at,
            "source_loader": self.source_loader,
            "auth_realm": self.auth_realm,
        }
        if self.validator_url_sha256 is not None:
            obj["validator_url_sha256"] = self.validator_url_sha256
        return obj

    def to_json(self) -> str:
        """Serialize exactly as the corpus does: sorted keys, indent 2, newline."""
        return json.dumps(self.to_dict(), indent=2, sort_keys=True) + "\n"

    @classmethod
    def from_dict(cls, obj: dict) -> Manifest:
        return cls(
            url=obj["url"],
            sha256_content=obj["sha256_content"],
            bytes=obj["bytes"],
            fetched_at=obj["fetched_at"],
            etag=obj.get("etag"),
            last_modified=obj.get("last_modified"),
            source_loader=obj.get("source_loader"),
            auth_realm=obj.get("auth_realm"),
            schema=obj.get("schema", MANIFEST_SCHEMA_TAG),
            validator_url_sha256=obj.get("validator_url_sha256"),
        )

    @classmethod
    def from_json(cls, text: str) -> Manifest:
        return cls.from_dict(json.loads(text))


ABSENT_SCHEMA_TAG = "earthsciio/absent/v1"


@dataclass
class AbsentMarker:
    """In-memory view of ``absent/<key>.json`` (``spec/cache-format.md`` §3.1):
    the source authoritatively reported ``url`` absent at ``recorded_at``.

    Schema: ``spec/schemas/absent.schema.json``. Written like a manifest:
    sorted keys, indent 2, trailing newline.
    """

    url: str
    recorded_at: str
    reason: str
    schema: str = ABSENT_SCHEMA_TAG

    def to_json(self) -> str:
        obj = {
            "schema": self.schema,
            "url": self.url,
            "recorded_at": self.recorded_at,
            "reason": self.reason,
        }
        return json.dumps(obj, indent=2, sort_keys=True) + "\n"

    @classmethod
    def from_json(cls, text: str) -> AbsentMarker:
        obj = json.loads(text)
        return cls(
            url=obj["url"],
            recorded_at=obj["recorded_at"],
            reason=obj.get("reason", ""),
            schema=obj.get("schema", ABSENT_SCHEMA_TAG),
        )


def utc_now_rfc3339() -> str:
    """Current UTC instant as ``YYYY-MM-DDTHH:MM:SSZ`` (manifest ``fetched_at``)."""
    now = _dt.datetime.now(_dt.timezone.utc).replace(microsecond=0)
    return now.strftime("%Y-%m-%dT%H:%M:%SZ")


# A fraction of a second, up to the offset or the end.
_FRACTION = re.compile(r"(?<=:\d\d)\.(\d+)(?=[+-]|$)")


def parse_rfc3339(value: str) -> _dt.datetime:
    """Parse an RFC 3339 / ISO 8601 timestamp to an aware UTC ``datetime``.

    Tolerates the trailing ``Z`` and fractional seconds of any length (Python
    3.9's ``fromisoformat`` accepts neither: it reads exactly 3 or 6 fraction
    digits). A naive input is assumed UTC.
    """
    text = value.strip()
    if text.endswith("Z") or text.endswith("z"):
        text = text[:-1] + "+00:00"
    # Fractional seconds to exactly 6 digits (truncated past microseconds).
    text = _FRACTION.sub(lambda m: "." + (m.group(1) + "00000")[:6], text, count=1)
    dt = _dt.datetime.fromisoformat(text)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=_dt.timezone.utc)
    return dt.astimezone(_dt.timezone.utc)
