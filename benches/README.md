# Benchmarks

## Native block scanner

Run the incremental scanner benchmark in release mode:

```sh
CH_CORE_BENCH_MS=150 cargo bench --bench block_scanner
```

The default run synthesizes 250,000-row and 1,000,000-row columns through the public column
model and encodes each one with `encode_block` before timing. It covers a wide
String, LowCardinality(String) with 1-, 2-, 4-, and 8-byte indexes (the wider
widths are byte-patched after `encode_block`, which selects UInt8 here),
Dynamic(String), structured JSON with a Dynamic path, fixed-width
AggregateFunction(sum), varint AggregateFunction(count),
AggregateFunction(sum, Nullable(Int32)), UInt64, and a prefix-heavy Dynamic
whose runtime type is an Enum16 with 4,096 long labels. No live server or
fixture file is required. The additional `TopLevelEnum` and `LongName` cases
exercise a top-level Enum8 with 256 long labels and a UInt64 column with a
1 MiB name. `CombinedHeader` puts both large name and Enum descriptor on the
same column. `MixedColumns` combines UInt64, Bool, Nullable(Int64), and wide
String columns to exercise checkpoint transitions. `JSONManyPaths` uses one row and one dynamic path for every ten
configured rows, giving 25,000 and 100,000 paths in the default run.

The runtime-shape follow-up cases add `DynamicMultiType`, whose rows rotate
through six block-local alternatives including SharedVariant, and two wide JSON
forms. `JSONWideV1` and `JSONWideFlattened` each carry 12 typed paths and 8
sparse Dynamic(String) paths. The V1 case also carries one shared-data overflow
pair every 32 rows. Filtered runs construct only matching cases. Full runs
encode source batches one at a time, so adding a shape does not retain all of
the source columns simultaneously. Every generated block is materialized by
the decoder during the untimed correctness pass before measurements begin.

Each size runs text headers at revisions 0 and 54460 and binary headers at
revision 54460. Each row reports whole-buffer decode, one-shot boundary scan,
and incremental scan with 64 B, 4 KiB, 16 KiB, 64 KiB, and 1 MiB feeds.
Incremental calls borrow successively longer prefixes of the same encoded allocation. The benchmark does
not copy the input once per feed. Timing uses the best of five calibrated
batches. If one operation already exceeds the target cell time, it uses the
best of three single-operation samples so a known quadratic baseline remains
practical to measure.

A benchmark-only counting allocator reports peak requested live heap bytes
above the pre-scan baseline and successful allocation/reallocation call counts
for 64 B and 1 MiB feeds, and checks that dropping the scanner restores the
baseline. These samples include all scanner metadata
and transient allocations while the block is incomplete. They exclude input
storage, source batches, allocator overhead, and RSS. Allocation accounting
is active during timings too, so compare results made with the same harness.

Useful controls:

```sh
# Run one named case.
CH_CORE_BENCH_FILTER=Dynamic CH_CORE_BENCH_MS=500 \
  cargo bench --bench block_scanner

# Change generated shape sizes.
CH_CORE_BENCH_ROWS=250000 CH_CORE_BENCH_PREFIX_LABELS=1024 \
  cargo bench --bench block_scanner

# Measure TCP INSERT validation and output copying for all LC index widths.
CH_CORE_BENCH_ROWS=1048576 CH_CORE_BENCH_MS=150 \
  cargo bench -p ch-tcp-proto --bench insert_data
```

When Cargo executes the bench target without `--bench`, such as under
`cargo test --all-targets`, it only performs correctness scans over 256 and
1,024 rows in all three modes and prints no timing table.

Results are not kept in this repo.
