# Store backends (spec/registries.md §3, spec/cache-format.md §2,6).
#
# `LocalStore` is the active `$EARTHSCIDATADIR` filesystem backend; `S3Store` is
# a registered stub. The cache key is store-independent, so swapping local→s3
# changes only where blobs live — never the key scheme or any reader.

const CACHE_VERSION = "v1"

"""
    LocalStore(root)

Local-disk cache rooted at `root` (= `\$EARTHSCIDATADIR`). On-disk form
(spec/cache-format.md §2), everything under the version dir so a format bump
invalidates the whole cache by changing one path segment:

    <root>/v1/blobs/<key[:2]>/<key>.<ext>   the downloaded blob
    <root>/v1/meta/<key>.json               the manifest
    <root>/v1/absent/<key>.json             an absence marker (§3.1)
    <root>/v1/locks/<key>.lock              per-blob advisory lock
    <root>/v1/tmp/<uuid>.part               atomic-rename staging
"""
struct LocalStore <: Store
    root::String
end
LocalStore(root::AbstractString) = LocalStore(String(root))

store_name(::LocalStore) = "local"

_vroot(s::LocalStore) = joinpath(s.root, CACHE_VERSION)
_blobdir(s::LocalStore, k) = joinpath(_vroot(s), "blobs", k[1:2])
_metapath(s::LocalStore, k) = joinpath(_vroot(s), "meta", string(k, ".json"))
_absentpath(s::LocalStore, k) = joinpath(_vroot(s), "absent", string(k, ".json"))
_lockpath(s::LocalStore, k) = joinpath(_vroot(s), "locks", string(k, ".lock"))
_tmpdir(s::LocalStore) = joinpath(_vroot(s), "tmp")

# Lookups are by <key>, never by extension (the suffix is human-debug only).
function get_blob(s::LocalStore, key::AbstractString)
    dir = _blobdir(s, key)
    isdir(dir) || return nothing
    for f in readdir(dir)
        dot = findfirst('.', f)
        stem = dot === nothing ? f : f[1:prevind(f, dot)]
        stem == key && return joinpath(dir, f)
    end
    return nothing
end

blob_exists(s::LocalStore, key::AbstractString) = get_blob(s, key) !== nothing

function staging_path(s::LocalStore)
    d = _tmpdir(s)
    mkpath(d)
    return joinpath(d, string(uuid4(), ".part"))
end

# Atomic commit: rename(2) the staged file into blobs/. The rename is the real
# guarantee — a reader never sees a partial file even without taking the lock.
#
# `had_blob = false` says the caller looked up `key` under its lock and found no
# blob, so a first write skips listing the fan-out directory.
function put_blob!(
        s::LocalStore, key::AbstractString, staged::AbstractString;
        ext::AbstractString = "", had_blob::Bool = true
    )
    dir = _blobdir(s, key)
    mkpath(dir)
    fname = if isempty(ext)
        key
    else
        string(key, startswith(ext, ".") ? ext : string(".", ext))
    end
    prefix = string(key, ".")
    prior = had_blob ?
        filter!(f -> f == key || startswith(f, prefix), readdir(dir; sort = false)) :
        String[]
    if length(prior) == 1
        existing = only(prior)
        # A reader may already hold the path to a lone legacy blob. `lstat`
        # classifies the entry itself: a legacy symlink's target may be
        # unreachable, and rename(2) replaces the link, not its target.
        if existing != fname
            st = lstat(joinpath(dir, existing))
            if islink(st) || isfile(st)
                fname = existing
            end
        end
    end
    target = joinpath(dir, fname)
    Base.Filesystem.rename(staged, target)
    for f in prior
        f == fname || rm(joinpath(dir, f); force = true)
    end
    return target
end

_put_fetched_blob!(s::Store, key, staged, ext, had_blob) =
    put_blob!(s, key, staged; ext = ext)
_put_fetched_blob!(s::LocalStore, key, staged, ext, had_blob) =
    put_blob!(s, key, staged; ext = ext, had_blob = had_blob)

get_meta(s::LocalStore, key::AbstractString) = read_manifest(_metapath(s, key))

function put_meta!(s::LocalStore, key::AbstractString, m::Manifest)
    return write_manifest(_metapath(s, key), m)
end

# Absence markers (spec/cache-format.md §3.1). A store without them (the
# fallbacks below) records nothing, so an offline read of a sparse chunk stays a
# cache miss.
get_absent(::Store, ::AbstractString) = nothing
put_absent!(::Store, ::AbstractString, ::AbsentMarker) = nothing
remove_absent!(::Store, ::AbstractString) = nothing

get_absent(s::LocalStore, key::AbstractString) = read_absent(_absentpath(s, key))

# Record the source's "not found", and drop the key's blob and manifest: no copy
# of an object the source says is gone may be served later.
function put_absent!(s::LocalStore, key::AbstractString, m::AbsentMarker)
    # Invalidate the old entry before publishing the marker.
    while (bp = get_blob(s, key)) !== nothing
        rm(bp; force = true)
    end
    rm(_metapath(s, key); force = true)
    write_absent(_absentpath(s, key), m)
    return nothing
end

remove_absent!(s::LocalStore, key::AbstractString) = rm(_absentpath(s, key); force = true)

# Crash recovery: `mkpidlock`'s default `stale_age=0` disables staleness detection,
# so a lock left by a CRASHED / SIGKILLed holder (never released) blocks every
# future fetch of that blob FOREVER. Pidfile refreshes a live holder's lock mtime
# every `stale_age/2` seconds, so a genuinely-held lock never ages out — only an
# unrefreshed (dead-holder) lock passes `stale_age` and is stolen. Default 120s
# (env-overridable) sits comfortably above any single blob fetch, the refresh
# interval, and the http transport's timeout+retry budget, so a live download is
# never stolen while a dead holder's lock self-heals in ≤120s.
_lock_stale_age() = parse(Float64, get(ENV, "EARTHSCIIO_LOCK_STALE_AGE", "120"))

# Per-blob advisory lock (spec §6): `mkpidlock` with wait=true blocks until the
# lock is free, so a Julia process and a Python process racing the same URL is
# safe and results in exactly one download. The lock scope is one blob fetch.
function lock_key(f::Function, s::LocalStore, key::AbstractString)
    lp = _lockpath(s, key)
    mkpath(dirname(lp))
    lk = mkpidlock(lp; wait = true, stale_age = _lock_stale_age())
    try
        return f()
    finally
        close(lk)
    end
end

# --- output store (WRITE path: a plain Zarr v3 directory tree) --------------
#
# The content-addressed cache above is the READ side (blobs keyed by hash). The
# WRITE side emits a REAL directory tree (`<base>/<array>/zarr.json`,
# `<base>/<array>/c/<shard coords>`), so it needs its own object `put` — but the
# commit discipline is IDENTICAL to `put_blob!`: stage to `tmp/<uuid>.part`, then
# `rename(2)` into place. The rename is the crash barrier (a reader never sees a
# partial shard/metadata object even without taking a lock). Local/parallel-FS
# only in Wave 1 (s3 multipart is a later wave; the `S3Store` stub stays as-is).

"""A fresh `<base>/tmp/<uuid>.part` staging path under an OUTPUT base directory
(the write-path mirror of [`staging_path`])."""
function output_staging_path(base::AbstractString)
    d = joinpath(base, "tmp")
    mkpath(d)
    return joinpath(d, string(uuid4(), ".part"))
end

"""
    put_object!(base, relpath, bytes) -> committed path

Atomically write `bytes` to `<base>/<relpath>`: stage under `<base>/tmp/`, then
`rename(2)` into place (the write-path mirror of [`put_blob!`]). The rename is
the real guarantee — a reader never sees a partial object."""
function put_object!(
        base::AbstractString, relpath::AbstractString,
        bytes::AbstractVector{UInt8}
    )
    staged = output_staging_path(base)
    target = joinpath(base, relpath)
    mkpath(dirname(target))
    try
        write(staged, bytes)
        Base.Filesystem.rename(staged, target)
    finally
        isfile(staged) && rm(staged; force = true)
    end
    return target
end

"""Run `f` under a `<base>/locks/<name>.lock` advisory `mkpidlock` — the same
crash-healing lock the READ side uses ([`lock_key`]). Guards concurrent metadata
rewrites (`zarr.json`, the output manifest) when multiple writers share a store."""
function with_output_lock(f::Function, base::AbstractString, name::AbstractString)
    lp = joinpath(base, "locks", string(name, ".lock"))
    mkpath(dirname(lp))
    lk = mkpidlock(lp; wait = true, stale_age = _lock_stale_age())
    try
        return f()
    finally
        close(lk)
    end
end

# --- s3 store (STUB; esio-9nb.8) --------------------------------------------

"""Registered stub for the future object-store backend (esio-9nb.8). Conditional
PUT / `If-None-Match` will be the lock analog. No network impl yet."""
struct S3Store <: Store end
store_name(::S3Store) = "s3"

const _S3_STUB = "s3 store is a registered STUB (esio-9nb.8); no object-store impl yet"
get_blob(::S3Store, ::AbstractString) = error(_S3_STUB)
blob_exists(::S3Store, ::AbstractString) = error(_S3_STUB)
staging_path(::S3Store) = error(_S3_STUB)
put_blob!(::S3Store, ::AbstractString, ::AbstractString; kwargs...) = error(_S3_STUB)
get_meta(::S3Store, ::AbstractString) = error(_S3_STUB)
put_meta!(::S3Store, ::AbstractString, ::Manifest) = error(_S3_STUB)
lock_key(::Function, ::S3Store, ::AbstractString) = error(_S3_STUB)
