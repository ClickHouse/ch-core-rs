# Changelog

All notable changes to ch-core-rs are recorded here, one section per release tag. Downstream language bindings pin this crate by git tag and rely on this file when repinning.

Release tags follow semver. Before 1.0, breaking changes increment the minor
version; patch releases remain backward compatible.

## Unreleased

- Add `Default` on `Schema` and `ColBatch`.
- Add `native::decode::decode_next_block_into` and
  `decode_next_block_binary_types_into` to decode one Native block into an
  existing `ColBatch`, reusing column and validity allocations across blocks
  with matching column shapes. Clean EOF leaves the batch unchanged; errors
  reset it to `ColBatch::default()`.
- Add `native::encode::encode_block_into`, `encode_block_binary_types_into`,
  `prepare_encode_block`, `prepare_encode_block_binary_types`,
  `PreparedBlock`, `encoded_block_len`, and `encoded_block_len_binary_types`.
  `encode_block` and `encode_chunked` now compute exact wire lengths before
  writing so output buffers are sized once without reallocation slack.
- Derive `Debug` and `Clone` on `EncodeOptions`.
- `ch-tcp-proto`: add `Connection::insert_block` and
  `InsertBlockError::Encode`. Uncompressed uploads encode a `ColBatch`
  directly into the outbound packet queue after pre-checking its exact wire
  length against `max_block_bytes`; compressed uploads reuse a bounded
  internal scratch buffer before LZ4 framing.
- `ch-tcp-proto`: add `Connection::recycle_block` to return consumed
  `Event::Data` buffers for reuse across blocks and consecutive queries, and
  `Connection::swap_output` to exchange queued output with a caller-owned
  `Vec<u8>` without reallocating.
- `ch-tcp-proto`: borrow complete single-chunk inbound compression frames in
  place without copying into frame scratch, preserve warm frame scratch across
  uncompressed telemetry packets, use the previous Data block length to size
  fragmented and multi-frame Data buffers, cap idle retained buffers (16 MiB
  for block, insert, and swapped output buffers; 2 MiB for frame scratch), and
  release them on terminal state transitions.

## v0.3.6

- Render `JSON(SKIP skip)` with a bare path, matching ClickHouse's Variant
  member names and order. Preserve repeated `SKIP REGEXP` clauses and keep their
  order in wire types.
- A JSON type decoded with unsorted `SKIP REGEXP` entries, for example from a
  binary type descriptor, no longer re-encodes. Native block encoding rejects
  unsorted entries in both text and binary header modes with a clear error.

## v0.3.5

- Preserve the server's Variant discriminator order in Native and TCP blocks,
  including Dynamic V1/V2 type tables and binary type descriptors. Add
  `parse_wire_type` for insert schemas and `native_header_columns` for exact
  textual header names.
- `parse_wire_type` and `parse_ch_type` can return different `ChType` orders
  for Variants with keyword Tuple fields.
- Native encode uses the supplied Variant member order and Dynamic typed child
  order without checking or reordering them. Callers must match the target
  server header order, for example by using `parse_wire_type` on the insert
  schema. A Dynamic column without SharedVariant is the exception. By default
  it is converted to V1/V2 with its typed children sorted by rendered name,
  which can swap keyword Tuple children on servers before 26.5. Set
  `flattened_dynamic` to keep their order.
- `ch-tcp-proto`: `insert_data` rejects a block whose Variant has the same
  members as the InsertSchema column of the same name in a different order,
  with the new `InsertBlockError::VariantOrderMismatch`. Blocks queued before
  InsertSchema and Dynamic member order are not checked.
- Binary Variant descriptors with more than 255 alternatives fail before
  decoding the alternatives.

## v0.3.4

- `decode_binary_value` and `encode_binary_value` support `Dynamic` in shared
  cells, including `Array(Dynamic)` and declared JSON paths.

## v0.3.3

- `ch-tcp-proto`: `finish_insert` can queue the INSERT terminator before
  `InsertSchema` after at least one upload block.
- `ch-tcp-proto`: Fix TCP INSERT failing with
  `unexpected server packet 3 in state FinishingInsert` on affected ClickHouse
  26.2, 26.3, and 26.4 releases. These releases send Progress after the INSERT
  terminator. The server may have already committed the rows.

## v0.3.2

- Accept unquoted keyword field names in `Tuple` and `Nested` type strings
  from older ClickHouse servers. Native decode returns `UnsupportedType` when
  these names change Variant or Dynamic V1/V2 discriminator order. The type
  parser rejects bare names that need quoting, such as `from`, `values` or
  `select`, in Variant declarations when quoting them would change the order.
- `ch-tcp-proto`: `insert_data` can send Native blocks before `InsertSchema`.
  If the server replies with an Exception or EndOfStream before the schema
  after early data was queued, the connection is no longer reusable.
  `FailureKind::InsertEndedBeforeSchema` identifies the EndOfStream case.
  `ProtocolError::TrailingInput` now displays "bytes followed the terminal
  server packet".

## v0.3.1

- `ch-tcp-proto`: `Query::with_setting_kind` can send optional settings and
  custom settings with a server-configured prefix. `Query::with_setting`
  continues to send important settings.

## v0.3.0

- `decode_binary_value` and `encode_binary_value` handle an `Array` or `Map`
  run of zero-width `Tuple()` values in constant time per tuple node instead of
  once per element. Before, a small nested value such as
  `Array(Tuple(Tuple(Tuple())))` could drive work far beyond its input size.
  The 1,000,000-element cap per container is unchanged.
- `decode_binary_value` returns `BinaryValueError::Invalid` for a caller-built
  `FixedString(0)` or `QBit(T, 0)` type, matching `encode_binary_value`.
- `ch-tcp-proto`: support compressed client-fed INSERT. Upload blocks and the
  empty upload terminator use LZ4 frames, with at most 1 MiB of plaintext per
  frame. Server schema blocks use the existing compressed receive path.
  `CompressedInsertUnsupported` is deprecated and no longer returned.
  Captured revision-54460 exchanges cover engine-written multi-frame uploads,
  server rejection, and recovery from errors before the upload schema.
- Changed: `ch-tcp-proto` Exceptions before `InsertSchema` now leave the
  connection `Ready` instead of `Failed`, for compressed and uncompressed
  INSERT. The request must have been taken and flushed, and the ordinary query
  Exception rules still apply. Exceptions during or after upload remain
  terminal, including after `finish_insert`.
- Fix `encode_block` rejecting `SimpleAggregateFunction(f, Nullable(T))` inside
  Array, Tuple, Map, Nested, and Variant with a mismatched-column error. Alias
  chains below Nullable now encode and decode in any position. Type headers and
  nullability checks are unchanged.
- `decode_binary_value` and `encode_binary_value` now support structured JSON
  instead of returning `Unsupported`, including JSON inside arrays, tuples, and
  maps. These on-demand helpers preserve typed paths and tagged shared paths.
  Bulk Dynamic and JSON shared cells stay opaque. Non-null Nothing values now
  return `Invalid` in both helpers.
- Binary type descriptors with 1001 to 2001 nodes now decode. The 2001-node
  budget is a crate resource limit. Type-depth errors now say
  `nesting exceeds 100` instead of `type nesting too deep`.
- ZSTD compression frames (method byte 0x90) now decode. Before, they returned
  `CompressionError::UnsupportedCodec`. A ZSTD frame that claims more output
  than its payload can hold fails early with `InvalidUncompressedSize`. Real
  server TCP ZSTD fixtures at revision 54460 cover this.
- New error variants: `CompressionError::ZstdMalformed`, for a ZSTD payload
  that libzstd rejects or that decodes to more than the claimed size, and
  `CompressionError::ZstdContextAllocationFailed`, for when libzstd cannot
  allocate its decompression context. Neither has fields.
- `CompressionError` now implements `Clone`, `PartialEq` and `Eq`.
- The new `zstd` dependency builds libzstd from C source, so building the crate
  now needs a C compiler.
- Crates that build on Rust 1.81 and make a fresh lockfile get jobserver
  0.1.35, which needs Rust 1.85. Run `cargo update -p jobserver --precise 0.1.34` once
  to fix it.
- CityHash128 now comes from the `cityhash-rs` crate. Checksums are the same.
- LZ4 is unchanged. It stays hand-written, and frames it writes are the same
  bytes as before.
- Add `compression::frame_header` and `FrameHeader`. They read a frame's
  declared sizes from its fixed 25-byte prefix, with the same limit and
  codec checks as decode, before the payload arrives. They also reject a
  plaintext size larger than the payload can expand to under the frame's
  codec, with the error decode returns for that case. Callers can check the
  sizes against their own memory budget before decompressing.
- `ch-tcp-proto`: add compressed SELECT with `Connection::with_compression`.
  Every Query on the connection then sets the compression flag and sends the
  external-data terminator as one LZ4 frame. Server Data, Totals and Extremes
  bodies are decoded frame by frame. Each frame picks NONE, LZ4 or ZSTD by its
  method byte. Plaintext size is checked against `max_block_bytes`, and frame
  length against the worst-case compressed size for that budget, before the
  payload is buffered. A bad frame fails the connection with
  `ProtocolError::Compression`. Real server
  fixtures at revision 54460 cover LZ4, NONE and ZSTD, multi-frame blocks,
  Totals and Extremes, a mid-stream exception, cancel, and reuse.
- Add `native::binary_value::write_binary_type_prefix` and
  `encode_binary_value`, the inverses of `read_binary_type_prefix` and
  `decode_binary_value`. They write one row of a decoded column as a binary
  type descriptor plus `serializeBinary` value, so bindings can build Dynamic
  SharedVariant cells and JSON shared data for `encode_block`. Coverage
  matches the decoder, and value bytes match the server's output. Descriptors
  match except SimpleAggregateFunction and AggregateFunction, which use the
  custom-name `0x2c` form that the server also accepts.
- `parse_ch_type` ignores whitespace between tokens, as the server does, so
  the multi-line `DESCRIBE TABLE` output (`print_pretty_type_names = 1`) and
  spellings like `Array( UInt8 )` parse. Canonical names, which is all a
  Native header carries, are parsed without allocating.
- Add a resumable `BlockScanner` for outer protocols to find one exact Native
  block boundary and inspect its declared row and column counts without
  materializing decoded column buffers or copying payload bytes. Partial String,
  Nullable, Array, Map, Tuple, LowCardinality, Variant, Dynamic, JSON, and
  AggregateFunction bodies and their runtime type-table prefixes resume within
  the current column instead of re-walking it after each transport read, so
  incremental feeds scan in linear time. Parsed top-level headers are
  checkpointed for fixed-width bodies too, and incomplete top-level binary
  descriptors retain grammar progress. The LowCardinality scan rejects the
  same malformed dictionaries and indexes that decode rejects, and the scan
  applies decode's 2 GiB String chunk limit and the Variant and Dynamic i32
  row guards. Flattened JSON scanning also enforces decode's cumulative
  synthetic-allocation budget across nested paths and columns. JSON paths use
  a counted prefix task rather than retaining one large task per path, and
  scanned paths retain only the count and the last name needed for validation.
  Binary runtime descriptor parsing must match the scanned boundary exactly; parser
  errors after a complete descriptor are fatal rather than resumable EOF.
- Reject repeated known `BlockInfo` fields in decode and scan. The server
  writer never emits repeats; this bounds incremental preamble scanning.
- Make `DecodeOptions` cloneable and copyable and allow future fields in
  `BlockBoundary::Complete` without breaking downstream matches using `..`.
- Treat a partial first VarUInt in either `BlockInfo` or the unframed
  revision-zero column count as `UnexpectedEof`. An entirely empty input
  remains a clean block boundary.
- Add uncompressed revision-54460 SELECT support to `ch-tcp-proto`, including
  Query parameters and settings, Data, Totals, Extremes, Progress,
  ProfileInfo, Log, ProfileEvents, Exception, and EndOfStream events, plus
  replay fixtures captured from ClickHouse 26.8. The driver contract is feed
  any amount, then drain `poll_event` until `None`. `feed` parses every byte
  it is given, so there is no backpressure or resume call, and event memory is
  proportional to the bytes fed since the last drain. `query` and `ping` are
  refused until events are drained.
- `ch-tcp-proto`: a `Query::with_parameter` value is exactly the text an HTTP
  `param_<name>` value would carry, the server's escaped text form, such as
  `\N` for NULL, `['a','b']` for an array, or `a\tb` for a String with a tab.
  The engine adds the single quoting layer that `readQueryParameters` undoes,
  so Array, Tuple, Map, and NULL parameters resolve as they do over HTTP. A
  raw tab or newline in a String value is rejected by the server, as over
  HTTP. `query` rejects a repeated parameter name with
  `ProtocolError::DuplicateName`, because TCP keeps the last value and HTTP
  the first.
- `ch-tcp-proto`: cap each Native block at `DEFAULT_MAX_BLOCK_BYTES` (1 GiB),
  configurable with `Connection::with_max_block_bytes`; values below
  `MIN_MAX_BLOCK_BYTES` (1 KiB) are raised to it. The cap covers Data, the
  end-of-data marker, Totals, Extremes, Log, and ProfileEvents blocks. Block
  buffers grow only with bytes received and never past the cap.
- `ch-tcp-proto`: a query Exception closes the connection
  (`State::Failed(FailureKind::ServerException)`) for codes 99, 101, 702,
  720, and 749, and whenever Exception is the first server response to a query
  that sent settings. This conservative policy covers failures while parsing
  setting values before the server creates a query context. Other query
  exceptions return to `Ready`; transport EOF still requires discarding the
  connection.
- `ch-tcp-proto`: setting values and parameter names and values are no longer
  limited to 64 KiB each; only the 64 MiB Query packet bound applies. Setting
  names retain their existing 64 KiB cap. The packet bound is exact: a packet of exactly 64 MiB is
  accepted, and `QueryOutputTooLarge.length` is the true packet length.
- `ch-tcp-proto`: `Event::ServerHello` and `Event::Exception` now hold
  `Box<ServerHello>` and `Box<ServerException>`, keeping `Event` at 56 bytes.
- `ch-tcp-proto`: `finish` after a protocol failure returns the error that
  failed the connection instead of `InvalidState`. Add
  `ProtocolError::InconsistentBlockBoundary` for an internal scanner
  inconsistency.
- `ch-tcp-proto`: add `Connection::effective_revision()` for decoding block
  payloads.
- `ch-tcp-proto`: the crate README documents and tests `run_select` (with a
  typed error), a per-payload `decode_payload`, and a Ping `health_check`,
  each run against the recorded captures over a fake stream.
- `ch-tcp-proto`: add uncompressed revision-54460 INSERT upload.
  `Connection::insert` queues the Query and moves to `AwaitingInsertSchema`;
  the server's zero-row sample block arrives as `Event::InsertSchema`,
  optionally preceded by raw-byte `Event::TableColumns` metadata. Then
  `insert_data` queues one validated client Native block per call and
  `finish_insert` queues the end-of-data marker before `Event::EndOfStream`.
  New states `AwaitingInsertSchema`, `Inserting`, and `FinishingInsert`.
  Rejected blocks return `ProtocolError::InvalidInsertBlock` with an
  `InsertBlockError` reason (`TooLarge`, `Decode`, `Truncated`,
  `TrailingBytes`, `NoColumns`) and leave state and output unchanged;
  `InsertOutputAllocationFailed` reports a failed output reservation.
  `NativeBlockTooLarge` now means only an inbound block and is always fatal.
  An Exception after `InsertSchema` is terminal. See the Changed entry above
  for an Exception before it. TableColumns fields
  share one `max_block_bytes` retention budget, and a declared field length
  above 64 times `max_block_bytes` fails as corruption with `StringTooLong`.
  Replay fixtures are captured from ClickHouse 26.8.
- `ch-tcp-proto`: a protocol failure, from `feed` or a failing `finish`, now
  discards queued output not yet returned by `take_output` in every state,
  including the handshake. Take output before feeding if it must be written
  regardless.
- LowCardinality index validation in `BlockScanner` and `insert_data` uses a
  separate inlined loop per index width, so it runs several times faster.
  Accepted input, errors and error order are unchanged.
- Add `ch-tcp-proto`, a sans-I/O ClickHouse TCP engine in a new
  `crates/ch-tcp-proto` workspace member. It runs the revision-54460
  handshake and Ping/Pong and reports server Exceptions as events. Drivers
  feed it bytes and send the bytes it returns. Sockets and TLS stay in the
  driver.

## v0.2.1

- Expose ClickHouse compression framing with CityHash128 1.0.2 verification,
  LZ4/NONE decode, and a pure Rust LZ4 writer. The frame reader reports bytes
  consumed so TCP engines can stop at the next packet and check that a block
  consumed all plaintext in its final frame. An into-buffer reader appends
  directly to caller-owned storage and returns frame metadata for that check.
  ZSTD remains unsupported.
- Add real-server HTTP and TCP compression fixtures at revision 54460,
  including a TCP Native block spanning multiple compression frames. Document
  the existing one-block decode entry for the planned packet engine.

## v0.2.0, 2026-09-01

- Add standalone `MultiPoint` decode, encode, and Arrow export for ClickHouse
  26.8. Extend `Geometry` with the server's appended discriminator 6 while
  preserving the existing discriminator assignments 0 through 5. Downstream
  matches on the public `GeoKind` enum must handle its new `#[non_exhaustive]`
  contract, and Geometry Arrow consumers now see seven geo children plus NULL.
  These public API and Arrow schema changes make this a breaking release from
  the 0.1 line.
- Reject decode or encode options above protocol revision 54485, the highest
  revision whose Native layout this crate supports. ClickHouse 26.8 advertises
  revision 54492, which enables a newer String size-stream layout, so bindings
  must cap negotiation at the exported `DBMS_TCP_PROTOCOL_VERSION`.

## v0.1.1, 2026-08-12

- StreamDecoder's block completeness scan is now resumable. Previously it restarted from the start of the partial block on every feed, costing O(block bytes x chunks) on large String blocks fed in transport-sized chunks. Scan progress is checkpointed per column for all types and per row for String and Nullable(String). No API or behavior change.

## v0.1.0, 2026-07-23

Initial release.

- Zero-dependency decoder and encoder for the ClickHouse FORMAT Native wire format as sent over HTTP.
- Streaming block decode into typed columnar buffers with Arrow C Data Interface export.
- Type coverage across the production type system, including numerics, strings, temporal types, Decimal, UUID, IP types, Enum, Array, Tuple, Map, Nullable, LowCardinality, Variant, Dynamic, JSON, QBit, geometry types, interval types, and supported AggregateFunction and SimpleAggregateFunction states.
- Encode support for INSERT bodies over the same type surface.
- Decode hardening: per-block cumulative allocation budgets, capacity caps bounded by remaining input, and an abort-on-unwind FFI contract.
