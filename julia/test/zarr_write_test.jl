# The `zarr` WRITER round-trip (Wave 1): write a small gridded dataset with
# `ZarrWriter` (sharded Zarr v3) across several `write_record!` calls, then read
# it back with the upgraded `ZarrReader`. Conformance is TOLERANCE-BASED on the
# DECODED arrays (RFC §16) + metadata equality — NOT byte-identity (Blosc
# container bytes are host/version dependent).
#
# The read side goes through the REAL reader path: a non-offline `Cache` with the
# `file://` transport fetches each `zarr.json` / shard object the writer emitted,
# so this exercises v3 detection, the sharding-codec decode, and array resize.

import Blosc      # activates EarthSciIOBloscExt for BOTH the encode and the decode
import CodecZstd  # activates EarthSciIOZstdExt — the plain v3 zstd (`:wasm`) codec
import JSON

const WTOL = 1.0e-10

# Build the OutputSchema for a var `temp(time, lat, lon)` over lon=4, lat=3, with
# a static `lon` coordinate and a growing `time` axis. Inner chunks are small so
# a shard packs several; the time-shard holds 2 records so 5 records => 2 full
# shards + a partial trailing shard (the close-flush path).
_demo_schema() = _demo_schema_profile(:diagnostic)

# The same demo schema under an arbitrary codec profile, so the `:diagnostic` and
# `:wasm` (plain v3 zstd) paths are exercised over IDENTICAL data.
function _demo_schema_profile(profile::Symbol)
    return OutputSchema(;
        dims = ["time" => 0, "lat" => 3, "lon" => 4],
        time_dim = "time",
        coords = [
            "lon" => (Float64[10.0, 20.0, 30.0, 40.0], Dict{String, Any}("units" => "degrees_east")),
            "lat" => (Float64[1.0, 2.0, 3.0], Dict{String, Any}("units" => "degrees_north")),
            "time" => (Float64[], Dict{String, Any}("units" => "seconds")),   # attrs only
        ],
        vars = ["temp" => OutputVar(["time", "lat", "lon"], Float64)],
        chunk_shape = Dict("time" => 1, "lat" => 2, "lon" => 2),
        shard_shape = Dict("time" => 2, "lat" => 2, "lon" => 4),
        profile = profile,
        attrs = Dict{String, Any}("title" => "writer round-trip"),
    )
end

# The value at (time k, lat i, lon j), chosen so any decoded cell is self-checking.
_cell(k, i, j) = 1000.0 * k + 10.0 * i + j

@testset "zarr writer: sharded v3 round-trip (write -> read decoded values)" begin
    dir = mktempdir()
    store_dir = joinpath(dir, "out.zarr")
    base_url = "file://" * store_dir

    schema = _demo_schema()
    w = ZarrWriter()
    h = write_open!(w, nothing, base_url, schema)

    nrec = 5
    slices = Vector{Matrix{Float64}}()
    for k in 1:nrec
        a = Float64[_cell(k, i, j) for i in 1:3, j in 1:4]   # (lat, lon)
        push!(slices, a)
        write_record!(w, h, Float64(k) * 100.0, Dict("temp" => a))
    end
    man = write_close!(w, h)

    # the writer produced a real directory tree
    @test isfile(joinpath(store_dir, "zarr.json"))
    @test isfile(joinpath(store_dir, "temp", "zarr.json"))
    @test isfile(joinpath(store_dir, "output_manifest.json"))

    # --- read back through the real reader (file:// transport, non-offline) ---
    cache = Cache(LocalStore(joinpath(dir, "cache")); offline = false)

    nds = read_store(
        ZarrReader(), cache, base_url;
        variables = ["temp", "lon", "lat", "time"]
    )

    temp = nds.variables["temp"]
    @test temp.dims == ["time", "lat", "lon"]
    @test size(temp.data) == (nrec, 3, 4)
    @test eltype(temp.data) == Float64
    for k in 1:nrec, i in 1:3, j in 1:4
        @test isapprox(temp.data[k, i, j], _cell(k, i, j); atol = WTOL)
    end

    # coordinates decoded correctly
    @test isapprox(nds.variables["lon"].data, Float64[10, 20, 30, 40]; atol = WTOL)
    @test isapprox(nds.variables["lat"].data, Float64[1, 2, 3]; atol = WTOL)
    @test nds.variables["lon"].dims == ["lon"]
    @test isapprox(nds.variables["time"].data, Float64[100, 200, 300, 400, 500]; atol = WTOL)

    # --- output manifest fingerprint ---
    @test man.format == "zarr"
    @test man.zarr_format == 3
    @test man.profile == "diagnostic"
    @test man.n_records == nrec
    @test man.last_t == 500.0
    @test man.time_dim == "time"
    @test length(man.time_shards) == 3          # 2 full (2+2) + 1 partial (1)
    @test man.time_shards[end].n == 1
    @test man.codec["cname"] == "zstd"

    rd = read_output_manifest(joinpath(store_dir, "output_manifest.json"))
    @test rd !== nothing
    @test rd.n_records == nrec
    @test rd.last_t == 500.0
    @test first(v["name"] for v in rd.vars) == "temp"

    # --- array_shape probe reads only zarr.json (v3), reports the grown shape ---
    @test array_shape(ZarrReader(), cache, base_url, "temp") == (nrec, 3, 4)
end

@testset "zarr writer: orthogonal select reads back a sub-region (v3 sharding)" begin
    dir = mktempdir()
    store_dir = joinpath(dir, "sel.zarr")
    base_url = "file://" * store_dir

    schema = _demo_schema()
    w = ZarrWriter()
    h = write_open!(w, nothing, base_url, schema)
    for k in 1:4
        a = Float64[_cell(k, i, j) for i in 1:3, j in 1:4]
        write_record!(w, h, Float64(k), Dict("temp" => a))
    end
    write_close!(w, h)

    cache = Cache(LocalStore(joinpath(dir, "cache")); offline = false)
    # time index 2 (0-based), lats {0,2}, lons {1,3}
    sel = Dict(
        "axes" => Any[
            Dict("indices" => [2]),
            Dict("indices" => [0, 2]),
            Dict("indices" => [1, 3]),
        ]
    )
    nds = read_store(ZarrReader(), cache, base_url; variables = ["temp"], select = sel)
    t = nds.variables["temp"]
    @test size(t.data) == (1, 2, 2)
    # 0-based sel -> 1-based cell(k=3, i∈{1,3}, j∈{2,4})
    @test isapprox(t.data[1, 1, 1], _cell(3, 1, 2); atol = WTOL)
    @test isapprox(t.data[1, 1, 2], _cell(3, 1, 4); atol = WTOL)
    @test isapprox(t.data[1, 2, 1], _cell(3, 3, 2); atol = WTOL)
    @test isapprox(t.data[1, 2, 2], _cell(3, 3, 4); atol = WTOL)
end

@testset "zarr writer: independent per-grid streams in one hierarchy" begin
    mktempdir() do dir
        base = joinpath(dir, "coupled.zarr")
        url = "file://" * base
        w = ZarrWriter()
        atmosphere = write_open!(w, nothing, url, _demo_schema(); group = "components/atmosphere")
        ocean_schema = OutputSchema(;
            dims = ["ocean_time" => 0, "depth" => 2], time_dim = "ocean_time",
            coords = ["depth" => ([10.0, 20.0], Dict("units" => "m"))],
            vars = ["temp" => OutputVar(["ocean_time", "depth"], Float64)],
            chunk_shape = Dict("ocean_time" => 1, "depth" => 2),
            shard_shape = Dict("ocean_time" => 2, "depth" => 2),
        )
        parent_meta = joinpath(base, "components", "zarr.json")
        parent = Dict(JSON.parsefile(parent_meta))
        @test JSON.parsefile(joinpath(base, "zarr.json"))["node_type"] == "group"
        @test parent["node_type"] == "group"
        parent["attributes"] = Dict("title" => "grids")
        write(parent_meta, JSON.json(parent))
        ocean = write_open!(w, nothing, base, ocean_schema; group = "components/ocean")

        write_record!(w, atmosphere, 10.0, Dict("temp" => fill(1.0, 3, 4)))
        write_record!(w, ocean, 60.0, Dict("temp" => [3.0, 4.0]))
        write_close!(w, atmosphere)
        write_close!(w, ocean)

        atmosphere = write_resume(w, nothing, url; group = "components/atmosphere")
        write_record!(w, atmosphere, 20.0, Dict("temp" => fill(2.0, 3, 4)))
        write_close!(w, atmosphere)

        atmosphere_base = joinpath(base, "components", "atmosphere")
        ocean_base = joinpath(base, "components", "ocean")
        @test_throws ArgumentError write_open!(
            w, nothing, url, _demo_schema(); group = "components/atmosphere"
        )
        bad_schema = OutputSchema(;
            dims = ["time" => 0], time_dim = "time",
            vars = ["ocean/temp" => OutputVar(["time"], Float64)],
            chunk_shape = Dict("time" => 1), shard_shape = Dict("time" => 1),
        )
        @test_throws ArgumentError write_open!(
            w, nothing, base, bad_schema; group = "components"
        )
        @test JSON.parsefile(parent_meta)["attributes"] == Dict("title" => "grids")
        @test read_output_manifest(base) === nothing
        @test read_output_manifest(atmosphere_base).n_records == 2
        @test read_output_manifest(ocean_base).n_records == 1
        @test read_record(atmosphere_base, "temp", 0) == fill(1.0, 3, 4)
        @test read_record(atmosphere_base, "temp", 1) == fill(2.0, 3, 4)
        cache = Cache(LocalStore(joinpath(dir, "cache")); offline = false)
        ds = read_store(
            ZarrReader(), cache, "file://" * ocean_base;
            variables = ["temp", "ocean_time", "depth"]
        )
        @test ds.variables["temp"].data == [3.0 4.0]
        @test ds.variables["ocean_time"].data == [60.0]
        @test ds.variables["depth"].data == [10.0, 20.0]
    end
end

@testset "zarr writer: group paths reject collisions with arrays and reserved names" begin
    mktempdir() do dir
        base = joinpath(dir, "collisions.zarr")
        w, schema = ZarrWriter(), _demo_schema()
        for group in ("", "/temp", "a//b", "../temp", "a/.", "tmp", "__reserved", "zarr.json")
            @test_throws ArgumentError write_open!(w, nothing, base, schema; group)
        end
        @test !ispath(base)

        write_close!(w, write_open!(w, nothing, base, schema; group = "temp"))
        @test_throws ArgumentError write_open!(w, nothing, base, schema)
        @test_throws ArgumentError write_open!(w, nothing, base, schema; group = "temp/temp")
        @test_throws ArgumentError write_open!(w, nothing, base, schema; group = "temp/temp/grid")
        @test JSON.parsefile(joinpath(base, "temp", "zarr.json"))["node_type"] == "group"
        @test JSON.parsefile(joinpath(base, "temp", "temp", "zarr.json"))["node_type"] == "array"
    end
end

@testset "zarr writer: checkpoint profile is lossless" begin
    dir = mktempdir()
    base_url = "file://" * joinpath(dir, "ckpt.zarr")
    schema = OutputSchema(;
        dims = ["time" => 0, "cell" => 6],
        time_dim = "time",
        coords = Pair{String, Tuple{Vector, Dict{String, Any}}}[],
        vars = ["q" => OutputVar(["time", "cell"], Float64)],
        chunk_shape = Dict("time" => 2, "cell" => 3),
        shard_shape = Dict("time" => 2, "cell" => 6),
        profile = :checkpoint
    )
    w = ZarrWriter()
    h = write_open!(w, nothing, base_url, schema)
    vals = [Float64[k + c / 7 for c in 1:6] for k in 1:3]
    for k in 1:3
        write_record!(w, h, Float64(k), Dict("q" => vals[k]))
    end
    m = write_close!(w, h)
    @test m.profile == "checkpoint"

    cache = Cache(LocalStore(joinpath(dir, "cache")); offline = false)
    nds = read_store(ZarrReader(), cache, base_url; variables = ["q"])
    q = nds.variables["q"]
    @test size(q.data) == (3, 6)
    for k in 1:3, c in 1:6
        @test q.data[k, c] == vals[k][c]        # lossless: exact equality
    end
end

# --- the `wasm` profile ------------------------------------------------------
#
# `:wasm` swaps the inner (per-chunk) compressor from the Blosc container to the
# STANDARD Zarr v3 `zstd` codec. It exists so the emitted store is loadable by a
# WebAssembly/browser Zarr reader: the `zarrs` crate's blosc support comes from
# `blosc-src`, whose vendored C sources don't build for `wasm32-unknown-unknown`,
# while the plain v3 `zstd` codec is pure Rust there. Sharding + crc32c index are
# unchanged (both are wasm-safe) — ONLY the inner compressor differs.

@testset "zarr writer: wasm profile emits plain v3 zstd (no blosc)" begin
    dir = mktempdir()
    store_dir = joinpath(dir, "wasm.zarr")
    base_url = "file://" * store_dir

    schema = _demo_schema_profile(:wasm)
    w = ZarrWriter()
    h = write_open!(w, nothing, base_url, schema)
    for k in 1:5
        a = Float64[_cell(k, i, j) for i in 1:3, j in 1:4]
        write_record!(w, h, Float64(k) * 100.0, Dict("temp" => a))
    end
    m = write_close!(w, h)

    @test m.profile == "wasm"
    @test m.codec["id"] == "zstd"
    @test m.codec["level"] == 5
    @test m.codec["checksum"] == false
    @test !haskey(m.codec, "cname")       # no blosc params leaked in

    # every array node declares bytes(little) + zstd inside sharding_indexed
    for arr in ("temp", "lon", "lat", "time")
        meta = JSON.parsefile(joinpath(store_dir, arr, "zarr.json"))
        @test [c["name"] for c in meta["codecs"]] == ["sharding_indexed"]
        scfg = meta["codecs"][1]["configuration"]
        inner = scfg["codecs"]
        @test [c["name"] for c in inner] == ["bytes", "zstd"]
        @test inner[1]["configuration"]["endian"] == "little"
        @test inner[2]["configuration"]["level"] == 5
        @test inner[2]["configuration"]["checksum"] == false
        @test !any(c["name"] == "blosc" for c in inner)
        @test meta["fill_value"] == 0.0            # never NaN
        # sharding index pipeline untouched
        @test [c["name"] for c in scfg["index_codecs"]] == ["bytes", "crc32c"]
    end
end

@testset "zarr writer: wasm profile round-trips (arrays, coords, attrs)" begin
    dir = mktempdir()
    store_dir = joinpath(dir, "wasm.zarr")
    base_url = "file://" * store_dir

    schema = _demo_schema_profile(:wasm)
    w = ZarrWriter()
    h = write_open!(w, nothing, base_url, schema)
    nrec = 5
    for k in 1:nrec
        a = Float64[_cell(k, i, j) for i in 1:3, j in 1:4]
        write_record!(w, h, Float64(k) * 100.0, Dict("temp" => a))
    end
    write_close!(w, h)

    cache = Cache(LocalStore(joinpath(dir, "cache")); offline = false)
    nds = read_store(
        ZarrReader(), cache, base_url;
        variables = ["temp", "lon", "lat", "time"]
    )

    temp = nds.variables["temp"]
    @test temp.dims == ["time", "lat", "lon"]
    @test size(temp.data) == (nrec, 3, 4)
    @test eltype(temp.data) == Float64
    for k in 1:nrec, i in 1:3, j in 1:4
        # zstd is lossless, so this is exact; assert on tolerance per RFC §16.6
        @test isapprox(temp.data[k, i, j], _cell(k, i, j); atol = WTOL)
        @test temp.data[k, i, j] == _cell(k, i, j)
    end

    @test isapprox(nds.variables["lon"].data, Float64[10, 20, 30, 40]; atol = WTOL)
    @test isapprox(nds.variables["lat"].data, Float64[1, 2, 3]; atol = WTOL)
    @test nds.variables["lon"].dims == ["lon"]
    @test isapprox(
        nds.variables["time"].data,
        Float64[100, 200, 300, 400, 500]; atol = WTOL
    )

    # CF attrs + dimension_names survive the codec swap
    tmeta = JSON.parsefile(joinpath(store_dir, "temp", "zarr.json"))
    @test tmeta["dimension_names"] == ["time", "lat", "lon"]
    @test tmeta["data_type"] == "float64"
    lmeta = JSON.parsefile(joinpath(store_dir, "lon", "zarr.json"))
    @test lmeta["attributes"]["units"] == "degrees_east"
    gmeta = JSON.parsefile(joinpath(store_dir, "zarr.json"))
    @test gmeta["attributes"]["title"] == "writer round-trip"

    @test array_shape(ZarrReader(), cache, base_url, "temp") == (nrec, 3, 4)
end

@testset "zarr writer: wasm and diagnostic profiles decode to the same values" begin
    dir = mktempdir()
    stores = Dict{Symbol, String}()
    for p in (:diagnostic, :wasm)
        sd = joinpath(dir, "$(p).zarr")
        stores[p] = sd
        w = ZarrWriter()
        h = write_open!(w, nothing, "file://" * sd, _demo_schema_profile(p))
        for k in 1:4
            a = Float64[_cell(k, i, j) for i in 1:3, j in 1:4]
            write_record!(w, h, Float64(k), Dict("temp" => a))
        end
        write_close!(w, h)
    end

    decoded = Dict{Symbol, Any}()
    for p in (:diagnostic, :wasm)
        cache = Cache(LocalStore(joinpath(dir, "cache_$(p)")); offline = false)
        nds = read_store(ZarrReader(), cache, "file://" * stores[p]; variables = ["temp"])
        decoded[p] = nds.variables["temp"].data
    end
    @test size(decoded[:diagnostic]) == size(decoded[:wasm])
    # both codecs are lossless => identical decoded arrays
    @test all(isapprox.(decoded[:diagnostic], decoded[:wasm]; atol = WTOL))
    @test decoded[:diagnostic] == decoded[:wasm]
end

# REGRESSION (streaming corruption): `write_flush!` interleaved with ordinary
# records mid-shard used to advance the shard index on a PARTIAL commit. The next
# record then jumped to the next shard's first slot, so the skipped slots read back
# as fill-valued (all-zero) phantom records, and `shape[time]` — a running sum of
# committed records — stopped covering the records written past the gap, silently
# losing the tail of the run. A durable barrier must never move a record.
#
# The flush cadence (3) deliberately does NOT divide the shard depth (2) so a flush
# lands both mid-shard and on a shard boundary, and 11 records cross five shards.
@testset "zarr writer: mid-shard write_flush! leaves no gap and loses no record" begin
    for flush_every in (1, 2, 3, 5)
        dir = mktempdir()
        store_dir = joinpath(dir, "flush.zarr")
        base_url = "file://" * store_dir

        schema = _demo_schema()          # shard_shape[time] == 2
        w = ZarrWriter()
        h = write_open!(w, nothing, base_url, schema)

        nrec = 11
        for k in 1:nrec
            a = Float64[_cell(k, i, j) for i in 1:3, j in 1:4]
            write_record!(w, h, Float64(k) * 100.0, Dict("temp" => a))
            k % flush_every == 0 && write_flush!(w, h)
        end
        man = write_close!(w, h)

        @test man.n_records == nrec
        @test man.last_t == nrec * 100.0
        # one manifest entry per shard actually occupied — a re-committed partial
        # shard REFRESHES its entry instead of pushing a duplicate.
        @test length(man.time_shards) == cld(nrec, 2)
        @test [s.index for s in man.time_shards] == collect(0:(cld(nrec, 2) - 1))
        @test sum(s.n for s in man.time_shards) == nrec

        cache = Cache(LocalStore(joinpath(dir, "cache")); offline = false)
        nds = read_store(ZarrReader(), cache, base_url; variables = ["temp", "time"])

        # no phantom slots: the time axis is exactly the records written, in order
        @test isapprox(
            nds.variables["time"].data,
            Float64[k * 100.0 for k in 1:nrec]; atol = WTOL
        )

        temp = nds.variables["temp"]
        @test size(temp.data) == (nrec, 3, 4)
        for k in 1:nrec, i in 1:3, j in 1:4
            @test isapprox(temp.data[k, i, j], _cell(k, i, j); atol = WTOL)
        end
    end
end

@testset "zarr writer: unknown codec profile is rejected" begin
    dir = mktempdir()
    @test_throws ErrorException write_open!(
        ZarrWriter(), nothing, "file://" * joinpath(dir, "bad.zarr"),
        _demo_schema_profile(:not_a_profile)
    )
end
