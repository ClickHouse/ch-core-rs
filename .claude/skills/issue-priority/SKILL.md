---
name: issue-priority
description: >
  Decide the priority of a `ClickHouse/ch-core-rs` issue: `Urgent`, `High`,
  `Medium`, or `Low`, for the org issue field **Priority**. Use this skill
  when the task is to "prioritize", "set the priority of", "rate", or "triage"
  an issue, or to explain why an issue has a given priority. It defines the
  reach tiers of the entry points and the column types, the severity rows, the
  base-level matrix, the modifiers, and the confidence.
---

# Issue priority

This skill is the single source of truth for the **Priority** of
`ClickHouse/ch-core-rs` issues. People and automated triage use the same
rules. Apply them in the same way to every reporter: a report of a workload, a
trace, or a reproduction with the public API is evidence, whoever sends it.

The value goes into the org issue field **Priority** (`Urgent`, `High`,
`Medium`, `Low`). The field is visible to org members only. An automated tool
sets the value once, never changes a value that is already set, and keeps the
level and its reason out of public comments.

## When to set no priority

Set no priority when one of these is true:

- A maintainer can close the issue with no further action: it is already fixed
  on `main`, a duplicate, works as intended, already supported, answered, or
  obsolete.
- Only a deprecated public API reaches the defect: an item with a
  `#[deprecated]` attribute, or an API that the docs call deprecated.
- The cause is in a binding, not in this repository. Bindings live in the
  client repositories, for example `rust/ch-core-py` of clickhouse-connect.
- The issue is a question, or it is about CI, the release process, or a
  discussion.

## Vulnerabilities that are not public yet

A security issue must not stay public with a description of how to reproduce
it. This section applies when a reproduction or code inspection confirms a
vulnerability that is not public yet, as the classification skill of this
repository defines it
([`../issue-classification/SKILL.md`](../issue-classification/SKILL.md), "A
vulnerability that is not public yet").

- Report it in a private GitHub vulnerability report for this repository
  (**Security** -> **Report a vulnerability**), never in a public issue,
  comment, or pull request. If a public issue reports it, copy the title, the
  text, and the comments of the issue into the report first.
- Set no Priority on the public issue, and do not comment on it, close it, or
  lock it. A maintainer decides whether to close or lock it, or to ask a
  repository administrator to delete it: closing does not hide the text of the
  issue.
- Rate the vulnerability with the rules below, and put the level and its reason
  into the private report as the proposed severity.

A vulnerability that is already public (a published CVE or GHSA, for example in
a dependency such as `zstd` or `cityhash-rs`) gets a Priority on the issue as
usual.

## 1. Reach

Applications do not call this crate directly. They reach it through a binding
in a client repository, for example the opt-in Rust codec of
clickhouse-connect (`native_codec="rust"`). So the reach comes from the path
that a binding calls and from the column type that the defect needs.

Find the tier of the **entry point** and the tier of the **column type** in the
tables below, and use the lower of the two. A defect that does not need a
particular column type (for example in the block header or in the
compressed-block framing) has the tier of its entry point. Use the entry point
that a binding calls, not the file that contains the defect: a defect in a
decoder that `decode_all_bytes` reaches has the tier of `decode_all_bytes`.

| Tier | Entry points |
| --- | --- |
| Core | the decode of a complete buffer or of a stream (`decode_all_bytes`, `decode_next_block`, `block_end`, `StreamDecoder`, `BlockScanner`), the encode for `INSERT` (`encode_block`, `encode_chunked`), `parse_ch_type`, the block structure (column and row counts, names, type names), the columnar model (`Column`, `ColBatch`, `ChunkedBatch`, the validity bitmaps), the default `DecodeOptions` and `EncodeOptions`, the error types |
| Common | the Arrow C Data export (`src/ffi/`, `export_chunks_to_stream`); the single values of `Dynamic` shared cells and `JSON` shared data (`decode_binary_value`, `encode_binary_value`, `read_binary_type_prefix`, `write_binary_type_prefix`); the compressed-block framing (`src/compression/`: LZ4, ZSTD, the CityHash128 checksum) |
| Narrow | the entry points for type names in the binary encoding (`decode_*_binary_types`, `encode_*_binary_types`, `block_end_binary_types`), which need a server setting that is not the default; the TCP protocol engine (`crates/ch-tcp-proto/`); an option of `DecodeOptions` or `EncodeOptions` that is not the default |
| Satellite | `benches/`, `scripts/` (fixture capture), the tests and their fixtures (`tests/`, the `tests` modules), `crates/ch-tcp-proto/examples/`, the docs (`README.md`, `CODEC_CONTRACT.md`, `COMPLETENESS.md`, `INTEGRATING.md`, `ARCHITECTURE.md`, `CHANGELOG.md`), the agent files in `.claude/` and `.agents/` |

| Tier | Column types |
| --- | --- |
| Core | integers up to 64 bits, `Float32`, `Float64`, `Bool`, `String`, `FixedString`, `Date`, `Date32`, `DateTime`, `DateTime64`, `Decimal`, `UUID`, `Enum8`, `Enum16`, `Nullable`, `LowCardinality`, `Array`, `Map`, `Tuple` |
| Common | `JSON`, `Dynamic`, `IPv4`, `IPv6`, `Int128`, `UInt128`, `Int256`, `UInt256`, `Nested`, `SimpleAggregateFunction` |
| Narrow | `Variant`, the geo types (`Point`, `Ring`, `LineString`, `MultiPoint`, `MultiLineString`, `Polygon`, `MultiPolygon`, `Geometry`), `QBit`, `Time`, `Time64`, `BFloat16`, `AggregateFunction`, `Interval*`, `Nothing` |

A defect in a wrapper or a container (`Nullable`, `LowCardinality`, `Array`,
`Map`, `Tuple`) that occurs with any inner type has the tier of the wrapper or
the container. A defect that needs one inner type has the lower tier of the
two: a defect of `Array(Variant(...))` that needs the `Variant` is Narrow.

**Then look at the trigger**: the input, the type parameter, the option, or the
server setting that the defect needs. A common entry point or type alone says
little. Rate the trigger of the defect, not the trigger of the reproduction in
the issue: a short reproduction often uses a rare value for a defect that
common values also show.

- When the defect needs a trigger that few applications have, use **Narrow**,
  also when the entry point and the type are Core or Common. Examples: an input
  that few applications send (control characters in an `Enum` name), a type
  parameter that few schemas use, a rare server setting.
- A trigger that is not the default can still be common, for example a setting
  that a common tool sets. Then keep the tier of the tables.
- Count a trigger once: when the tables already give a tier to it (for example
  the binary encoding of type names, which is Narrow), it does not lower the
  tier again.
- When you cannot tell how common the trigger is, keep the tier of the tables.
- The trigger never gives Satellite, and never raises the tier.

## 2. Severity

**Check the contract first.** Compare the reported behavior with
`CODEC_CONTRACT.md`, the docs, the tests, and the earlier decisions of the
maintainers. A request to change a behavior that the contract or the tests
define is a proposal: rate it as a feature request (last row), not as a defect.
A type that the crate does not support yet, and that returns an error, is a
feature request.

Then name the **impacts** of the issue with the classification skill of this
repository
([`../issue-classification/SKILL.md`](../issue-classification/SKILL.md)): none,
one, or more of Security (part vulnerability or part authentication), Data
integrity, Stability, and Performance. Most issues have none.

Then use the first severity row that fits. With more than one impact, the
highest row applies:

| Severity | Use when |
| --- | --- |
| Wrong data or security | impact **Data integrity**: decode returns a value that is different from the value that the server sent, or encode writes bytes that the server stores as a different value, with no error (also a stream that loses synchronization with no error); or impact **Security** with a vulnerability (for a vulnerability in a dependency: only when the crate calls the vulnerable code) |
| Broken, no workaround | the feature fails (an `Err` value for valid input, a hang, a panic, a leak), and the binding has no reasonable workaround; also an error of the wrong variant, when the binding cannot tell it from another failure. The impact **Stability** uses this row when there is no reasonable workaround; also impact **Performance** when a supported workload can no longer finish within its time or memory budget |
| Workaround exists | the feature fails, but the binding or the application can avoid the failure with a small change (name the workaround in the reason); also impact **Performance** of a defect: a correct result with a measured slowdown or memory use that materially delays a workload, and a Performance defect with no measurement yet (a request to make an operation faster is a feature request: last row) |
| Cosmetic, docs, feature | an error message that is wrong, not clear, or incomplete when the variant of the error is correct, documentation, a feature request (also support for a new type); also a request to make an operation faster, and a dependency update (also one for a vulnerability in a dependency, in code that the crate does not call); also impact **Performance** of a defect with a small measured effect on the workload (for example 5% slower) |

**A reasonable workaround** keeps the result that the caller asked for, with a
small and safe change (name it in the reason). These are not reasonable
workarounds: a change to another format, protocol, or transport, skipping a
required check, and a check of every returned value. When the only workaround
for a failure is one of these, use the row "Broken, no workaround" in place of
"Workaround exists". An issue that the row "Wrong data or security" fits stays
in that row, also when its only workaround is one of these. Rate the impact
Performance by its effect (the Performance parts of the rows above), not by its
workaround.

An issue that has the impact Security with no vulnerability (an authentication
method of the `ch-tcp-proto` handshake that does not work or is missing) does
not use the first row. Rate a method that does not work by its failure, and a
request for a missing method as a feature request.

## 3. Base level

| Severity / Reach | Core | Common | Narrow | Satellite |
| --- | --- | --- | --- | --- |
| Wrong data or security | Urgent | Urgent | High | Medium |
| Broken, no workaround | High | High | Medium | Low |
| Workaround exists | Medium | Medium | Low | Low |
| Cosmetic, docs, feature | Low | Low | Low | Low |

## 4. Modifiers

Apply them in this order:

1. **Security with a shown path from untrusted input.** The issue or a
   reproduction shows how a value that an application takes from its users,
   or bytes from a server or a network that is not trusted, reach the defect:
   `Urgent` at any reach. Skip the other modifiers. Undefined behavior in an
   `unsafe` block (an out-of-bounds read or write in the typed-buffer fast
   path, a buffer of `src/ffi/` that is released while a consumer still holds
   it) is a candidate: check it with the classification skill ("Hostile server
   or network"). If no such path is shown, rate the defect by the failure that
   it shows. A vulnerability that is not public yet goes to a private
   vulnerability report, not to a public issue (see "Vulnerabilities that are
   not public yet").
2. **Panic on untrusted input.** A panic, an abort, or a stack overflow when
   the crate reads malformed or truncated bytes, or a malformed type name: at
   least `High`. `AGENTS.md` makes "no panics on untrusted input" an invariant
   of this crate.
3. **Regression in the latest release:** up one level. This can give
   `Urgent`. It is a regression only when the latest release tag shows the
   problem and the tag before it does not. The tags are `vX.Y.Z` (for example
   `v0.3.0`). Bindings pin a tag, so name the tag in the reason.

## 5. Confidence

A missing reproduction lowers the confidence, not the level. Record the
confidence with the value when the tool that sets it supports it:

| Confidence | Use when |
| --- | --- |
| `HIGH` | a run shows the problem (or, for a feature, code inspection confirms its absence on `main`) |
| `MEDIUM` | code inspection shows a defect, but no reproduction was run |
| `LOW` | the report lacks what a reproduction needs, or a run did not show the problem |

## 6. Reason

Write one line with the value:

`<tier> (<entry point>, <type>) | <impacts, or "no impact"> | <severity> | <modifiers, or "no modifier"> -> <level>.`

Name the workaround when the severity is "Workaround exists". When the trigger
sets the tier, name it after the path, for example
`Narrow (decode_all_bytes, Enum8; trigger: control characters in an Enum name)`.
For the impact Performance, give the measurements before and after, and the
limit that the workload hits. When the confidence is `LOW`, say what is
missing.
