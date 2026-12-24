# ch-core-rs

A shared Rust core for the ClickHouse `FORMAT Native` wire format. It decodes
Native bytes into typed, Arrow-compatible columnar buffers and encodes those
buffers back to Native bytes for `INSERT`. Each language client wraps it with
a thin binding.

The workspace also has [`ch-tcp-proto`](crates/ch-tcp-proto/README.md), a
sans-I/O engine for the ClickHouse native TCP protocol built on this codec.

```
ClickHouse server
      |
      |  FORMAT Native bytes (HTTP, or TCP via ch-tcp-proto)
      v
+---------------------------+
|        ch-core-rs         |  type parsing, block decode and encode,
|                           |  columnar buffers, compression frames
+---------------------------+
      |
      |  typed buffers: Vec<i64>, offsets + data, packed bitmaps
      v
  thin per-language bindings (live in the client repos)
      |
      v
  NumPy / Arrow capsule (Python), TypedArray (JS), ...
```

## Why

Every ClickHouse client reimplements type parsing, Native block decoding, null
maps, and the long tail of types, and redoes it on every server release. A
wire-format bug produces silently corrupt columns, so one audited codec beats
one per client.

- **Type fidelity.** The type model keeps ClickHouse semantics that host or
  Arrow types can blur, such as `DateTime64` precision and timezone,
  `FixedString` width, and exact integer width.
- **Zero-copy.** Buffers follow Arrow layout, so they export through the Arrow
  C Data and C Stream interfaces without copying, or map directly onto native
  containers.
- **Streaming.** The decoder takes transport chunks as they arrive and emits
  each block as it completes.

The core owns binary decode and encode, the type model, and the buffer layout.
Bindings own everything runtime-specific: host scalar types, null handling,
backpressure, and the public client API.

## How it works

The decoder reads Native bytes from a complete buffer or from streamed chunks
and produces:

```text
ChunkedBatch
  schema                      ClickHouse logical types (ChType)
  chunks: Vec<Arc<ColBatch>>  one chunk per non-empty Native block, never merged
    columns: Vec<Column>      typed values / offsets / data / bitmaps
```

Blocks are never merged, so chunks map directly onto Arrow record batches.
Zero-row blocks contribute the schema but are dropped from `chunks`.
Fixed-width columns are one contiguous buffer, strings are offsets plus data,
and booleans and validity are bit-packed bitmaps.

Streaming uses a push API:

```text
StreamDecoder::feed(bytes) -> complete decoded blocks
StreamDecoder::finish()    -> final blocks or truncated-stream error
```

See `ARCHITECTURE.md` for the internals and `CODEC_CONTRACT.md` for the
per-type contract in both directions.

## Scope

Implemented:

- Whole-buffer and streaming decode of Native blocks.
- Encode of every decoded type back to Native blocks for `INSERT`, accepted by
  a live server over HTTP and TCP.
- Arrow C Data stream export.
- Compression frames: decode LZ4, ZSTD, and NONE, encode LZ4, verify
  CityHash128 checksums.
- Malformed input returns errors, never panics.
- `ch-tcp-proto`: handshake, Ping, SELECT, and INSERT, with optional
  compression, at protocol revision 54460.

Not implemented:

- Sparse and replicated column serialization.
- TCP query cancellation and external tables.
- Language-specific materialization. Bindings own this by design.

## Supported types

- `Bool`
- `Int8`, `Int16`, `Int32`, `Int64`, `Int128`, `Int256`
- `UInt8`, `UInt16`, `UInt32`, `UInt64`, `UInt128`, `UInt256`
- `Float32`, `Float64`, `BFloat16`
- `QBit(BFloat16|Float32|Float64, N)`
- `Decimal(P, S)`
- `String`, `FixedString(N)`
- `Date`, `Date32`, `DateTime`, `DateTime64(P[, tz])`, `Time`, `Time64(P)`
- `IntervalYear` through `IntervalNanosecond`
- `UUID`, `IPv4`, `IPv6`
- `Enum8(...)`, `Enum16(...)`
- `Nothing`
- `Nullable(T)`
- `LowCardinality(T)`, except server-forbidden inner types such as `Nothing`,
  `Decimal`, `DateTime64`, `Time64`, and `Enum`
- `Array(T)`, `Tuple(T1, ...)`, `Map(K, V)`, `Nested(...)`
- `Variant(T1, ...)`, `Dynamic`, `JSON`
- `Geometry` and the seven geo aliases
- `SimpleAggregateFunction(func, T)`
- `AggregateFunction` states for `count`, `nothingUInt64`, `nothingNull`, and
  `sum` over plain or Nullable numeric and Enum arguments

Unsupported types return an error rather than a guess. `COMPLETENESS.md`
tracks per-type status.

## Roadmap

In rough priority order:

1. Sparse and replicated column serialization, needed before the TCP engine
   revision can go above 54464.
2. Per-runtime zero-copy adapters: JS `TypedArray` over an external
   `ArrayBuffer`, NumPy export that does not go through Arrow.
3. A streaming encode API for inserts.
4. TCP query cancellation.

## Using the crate

Bindings live in the language client repos. `INTEGRATING.md` is the guide for
client maintainers.

Depend on a release tag:

```toml
[dependencies]
ch-core-rs = { git = "https://github.com/ClickHouse/ch-core-rs.git", tag = "v0.3.6" }
```

The crate is not on crates.io by design. Releases are semver tags. Before 1.0,
breaking changes bump the minor version. `CHANGELOG.md` records every release.

The MSRV is Rust 1.81 and applies to consumers too. On 1.81 a fresh lockfile
picks jobserver 0.1.35, which needs 1.85. Pin it back with
`cargo update -p jobserver --precise 0.1.34`. The `zstd` dependency builds
libzstd from C source, so a C compiler is needed.

For development, use a path dependency, a `rev = "<commit>"` pin, or a
`[patch]` in `.cargo/config.toml`.

Entry points:

- Decode: `native::decode::decode_all_bytes`,
  `decode_next_block` / `decode_next_block_into` (with `ColBatch::default()`)
  for already-framed blocks, or `native::stream_decoder::StreamDecoder` for
  streams.
- Encode: `native::encode::encode_block`, `encode_block_into`,
  `prepare_encode_block`, `encoded_block_len`, and `encode_chunked`.
- Binary type headers: if the server sets
  `output_format_native_encode_types_in_binary_format=1`, use the
  `decode_*_binary_types` / `decode_*_binary_types_into` functions. Bytes from
  `encode_*_binary_types` / `encode_*_binary_types_into` /
  `prepare_encode_block_binary_types` (measured with
  `encoded_block_len_binary_types`) need
  `input_format_native_decode_types_in_binary_format=1` on the INSERT.
- Dynamic shared cells and JSON shared-data values stay binary during bulk
  decode. Decode one on demand with
  `native::binary_value::read_binary_type_prefix` and `decode_binary_value`.
  The matching writers build cells for encode.
- TCP: see the [`ch-tcp-proto` README](crates/ch-tcp-proto/README.md) for the
  driver loop and tested examples.

## Repo layout

- `src/schema.rs`: ClickHouse logical type model.
- `src/column.rs`: Arrow-compatible column buffers.
- `src/batch.rs`: `ColBatch` and `ChunkedBatch`.
- `src/bitmap.rs`: validity bitmaps.
- `src/native/`: type parsing, block decode, stream decode, block encode,
  on-demand binary values.
- `src/compression/`: compression frames, CityHash128, LZ4, ZSTD.
- `src/ffi/mod.rs`: Arrow C Data Interface export.
- `crates/ch-tcp-proto/`: the TCP protocol engine.

## Testing

```sh
cargo test
```

This tests both workspace crates. Tests use synthesized wire bytes plus
committed captures from a live server, so CI needs no server.

Refresh the HTTP Native fixtures with `scripts/gen_fixtures.sh`. It reads
`CLICKHOUSE_CONNECT_TEST_HOST`, `_PORT`, `_USER`, and `_PASSWORD`, defaulting
to `localhost:8123` as `default` with no password. The TCP captures come from
the `scripts/gen_tcp_*.py` scripts. After moving `.server-ref`, regenerate
the fixtures and update `tests/fixtures/README.md` with the capture version.

## Status

Under active development. The API is not stable yet. Decode and encode are at
type parity and verified against a live server.

## License

Apache-2.0. See `LICENSE`.
