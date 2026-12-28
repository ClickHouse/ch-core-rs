//! Parses ClickHouse type strings into [`ChType`] and answers type-shape
//! questions shared by decode and encode.
//!
//! No wire I/O lives here: the parser takes a `&str` and returns an
//! `Option<ChType>`, so it is self-contained.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;

use crate::native::aggregate_function::aggregate_state_codec;
use crate::native::protocol::MAX_TYPE_DEPTH;
use crate::schema::{
    ChType, GeoKind, IntervalKind, QBitElementType, GEOMETRY_EXPANSION_DEPTH,
    JSON_DEFAULT_MAX_DYNAMIC_PATHS, JSON_DEFAULT_MAX_DYNAMIC_TYPES, JSON_MAX_DYNAMIC_PATHS,
    JSON_MAX_DYNAMIC_TYPES, JSON_MAX_TYPED_PATHS, QBIT_MAX_DIMENSION,
};

// ---------------------------------------------------------------------------
// Type name parsing
// ---------------------------------------------------------------------------

/// Parse a ClickHouse type name string into a [`crate::schema::ChType`].
///
/// Sorts Variant alternatives by canonical name, comparing enum entries in
/// numeric order. Use [`parse_wire_type`] for a type printed by the server.
///
/// Accepts canonical ClickHouse type names,
/// including the `Nullable`, `LowCardinality`, `Array`, `Tuple`, `Map`,
/// `Variant`, and `Dynamic`
/// container forms. Returns `None` for an unsupported or malformed name. The
/// input is treated as untrusted wire data: parsing is depth-bounded (see
/// `MAX_TYPE_DEPTH`) and never panics.
///
/// Whitespace between tokens is insignificant, as it is for the server, so the
/// multi-line form that `DESCRIBE TABLE` and `system.columns` print by default
/// (`print_pretty_type_names = 1`) parses to the same type as the canonical
/// form. A Variant with bare field names that need quoting, such as `from`,
/// `values` or `select`, is unsupported if quoting them changes the
/// alternative order.
pub fn parse_ch_type(type_name: &str) -> Option<ChType> {
    parse_ch_type_depth(
        &normalize_type_whitespace(type_name),
        0,
        TypeParseMode::Logical(None),
    )
}

/// Parse a server-printed type name in wire order.
///
/// Normalizes whitespace and returns `None` for unsupported or malformed names.
/// Variant discriminators index alternatives in the supplied order. The parser
/// allows at most 255 parts, drops alternatives that resolve to `Nothing`, and
/// rejects duplicates by canonical name. Rendering the result preserves
/// alternative order and uses core's identifier quoting.
pub fn parse_wire_type(type_name: &str) -> Option<ChType> {
    parse_ch_type_depth(
        &normalize_type_whitespace(type_name),
        0,
        TypeParseMode::Wire,
    )
}

/// Parse a text type name with SQL regexp sorting and supplied Variant order.
pub(crate) fn parse_text_header(type_name: &str) -> Option<ChType> {
    parse_ch_type_depth(
        &normalize_type_whitespace(type_name),
        0,
        TypeParseMode::TextHeader,
    )
}

#[derive(Clone, Copy)]
enum TypeParseMode<'a> {
    // Track bare field names that need quoting within the current Variant.
    Logical(Option<&'a Cell<bool>>),
    Wire,
    TextHeader,
}

/// Rewrite insignificant whitespace in a type name to the canonical spacing
/// the arms of [`parse_ch_type_depth`] expect, leaving quoted text untouched.
///
/// Outside `'...'` and `` `...` `` spans (backslash escapes honored, as in
/// [`split_top_level_commas`]), every run of ASCII whitespace becomes one
/// space, and that space is dropped at either end of the string, after `(`,
/// and before `(`, `)`, or `,`. The single space after a comma is kept,
/// because the canonical form has it and some arms store their arguments
/// verbatim (an `AggregateFunction` parameter list, for example), so removing
/// it would change what `Display` writes back.
///
/// A canonical name, which is everything a Native block header carries, needs
/// no rewrite and is returned borrowed, so the decode path does not allocate.
/// An unterminated quote is copied through as is and left for the parser to
/// reject.
pub(crate) fn normalize_type_whitespace(s: &str) -> Cow<'_, str> {
    let bytes = s.as_bytes();
    // Allocated on the first byte that differs from the input.
    let mut out: Option<Vec<u8>> = None;
    let mut last: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            // Keep one space only between two tokens that are not parens or a
            // comma on the right, and never at either end of the string.
            let keep = !matches!(
                (last, bytes.get(i)),
                (None, _) | (_, None) | (Some(b'('), _) | (_, Some(b'(' | b')' | b','))
            );
            let unchanged = keep && i - start == 1 && bytes[start] == b' ';
            if !unchanged && out.is_none() {
                out = Some(bytes[..start].to_vec());
            }
            if keep {
                if let Some(o) = out.as_mut() {
                    o.push(b' ');
                }
                last = Some(b' ');
            }
            continue;
        }
        let end = if b == b'\'' || b == b'`' {
            quoted_span_end(bytes, i)
        } else {
            i + 1
        };
        if let Some(o) = out.as_mut() {
            o.extend_from_slice(&bytes[i..end]);
        }
        last = Some(bytes[end - 1]);
        i = end;
    }
    match out {
        None => Cow::Borrowed(s),
        // Only ASCII whitespace bytes were dropped or replaced, and every other
        // byte was copied in order, so the output is still valid UTF-8.
        Some(o) => Cow::Owned(String::from_utf8(o).unwrap_or_else(|_| s.to_owned())),
    }
}

/// End (exclusive) of the quoted span opening at `bytes[start]`, or the end of
/// the input when the quote is unterminated.
fn quoted_span_end(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Parse a ClickHouse type name at nesting depth `depth`, rejecting anything past
/// [`MAX_TYPE_DEPTH`] so an unbounded hostile type string cannot overflow the
/// stack. Each recursing arm (`Nullable`, `LowCardinality`, `Array`) calls this
/// with `depth + 1`; the non-recursive leaf arms are depth independent.
fn parse_ch_type_depth(type_name: &str, depth: usize, mode: TypeParseMode<'_>) -> Option<ChType> {
    // Bound recursion before doing any work at this level. A rejected over-deep
    // type surfaces as `UnsupportedType`, exactly like any other unparseable
    // header.
    if depth > MAX_TYPE_DEPTH {
        return None;
    }

    // Nullable wrapper. ClickHouse forbids a `Nullable`, a `LowCardinality`, or an
    // `Array` directly inside a `Nullable`: the only legal nesting with
    // LowCardinality is `LowCardinality(Nullable(T))`, never the reverse,
    // `Nullable(Nullable(T))` does not exist at all, and
    // `DataTypeArray::canBeInsideNullable()` is false so `Nullable(Array(T))` is
    // not constructible. An honest server never emits any of these, but the type
    // string is untrusted wire input, so reject them here. `decode_column` and
    // `skip_column_data` unwrap exactly one `Nullable` and handle `LowCardinality`
    // and `Array` only at the top level; accepting a nested wrapper would let those
    // inner wrappers reach an `unreachable!` on malformed bytes (AGENTS.md invariant
    // 2: no panics on malformed input). `Nullable(Map(K, V))` is likewise not
    // constructible (`DataTypeMap::canBeInsideNullable()` is false), so `Map` is
    // rejected here too. `Nullable(Tuple(...))` IS legal
    // (`DataTypeTuple::canBeInsideNullable()` is true at v26.6.1.1193-stable; the
    // `enable_nullable_tuple_type` DDL gate is a creation-time concern with no wire
    // effect), so `Tuple` deliberately passes this guard.
    if let Some(inner) = type_name.strip_prefix("Nullable(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let inner_type = parse_ch_type_depth(inner, depth + 1, mode)?;
            // `Nested` is an `Array` and the array-based geo kinds
            // (`Ring`/`LineString`/`Polygon`/`MultiLineString`/`MultiPolygon`/
            // `MultiPoint`) expand to `Array`, so `Nullable` over any of them is
            // as illegal as `Nullable(Array(T))`
            // (`DataTypeArray::canBeInsideNullable()` is false).
            // `Nullable(Point)` IS legal (Point is a `Tuple`, and
            // `DataTypeTuple::canBeInsideNullable()` is true). A
            // `SimpleAggregateFunction` inner delegates to its physical type, so
            // `Nullable(SAF(T))` is legal iff `Nullable(T)` is:
            // [`can_be_inside_nullable`] resolves the alias before deciding.
            if !can_be_inside_nullable(&inner_type) {
                return None;
            }
            return Some(ChType::Nullable(Box::new(inner_type)));
        }
    }

    // LowCardinality wrapper. The inner type is parsed recursively, so
    // LowCardinality(Nullable(String)) yields LowCardinality(Nullable(String)).
    if let Some(inner) = type_name.strip_prefix("LowCardinality(") {
        if let Some(inner) = inner.strip_suffix(')') {
            return parse_ch_type_depth(inner, depth + 1, mode)
                .map(|t| ChType::LowCardinality(Box::new(t)));
        }
    }

    // Array wrapper. The element type is parsed recursively, so
    // `Array(LowCardinality(String))` yields `Array(LowCardinality(String))`. The
    // element may itself be `Nullable`, `LowCardinality`, or a further `Array`;
    // there is no inner-type restriction. The array is never wrapped in an outer
    // `Nullable` (rejected by the guard in the `Nullable(` arm above).
    if let Some(inner) = type_name.strip_prefix("Array(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let inner_type = parse_ch_type_depth(inner, depth + 1, mode)?;
            return Some(ChType::Array(Box::new(inner_type)));
        }
    }

    // Variant(T1, ...). The server canonicalizes alternatives by their full
    // type name through a std::map, drops Nothing, and collapses duplicates
    // before assigning global UInt8 discriminators. Normalize to server order
    // in a declaration. Wire headers already supply discriminator order.
    // The resulting list must contain 1..=255 alternatives because 255 is
    // the reserved NULL discriminator. Direct Nullable, LowCardinality(Nullable), and Variant
    // alternatives are rejected by the Variant parser; nested
    // occurrences inside Array/Tuple/Map remain legal.
    if let Some(inner) = type_name.strip_prefix("Variant(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let parts = split_top_level_commas(inner.trim_matches(' '))?;
            // The server prints at most 255 alternatives. Check the raw count
            // before allocating a ChType per alternative.
            if parts.len() > u8::MAX as usize {
                return None;
            }
            if !matches!(mode, TypeParseMode::Logical(_)) {
                let mut alternatives = Vec::with_capacity(parts.len());
                let mut names = std::collections::HashSet::with_capacity(parts.len());
                for part in parts {
                    let ty = parse_ch_type_depth(part.trim_matches(' '), depth + 1, mode)?;
                    if resolves_to_nothing(&ty) {
                        continue;
                    }
                    if !is_valid_variant_alternative(&ty) || !names.insert(ty.canonical_sort_name())
                    {
                        return None;
                    }
                    alternatives.push(ty);
                }
                return (!alternatives.is_empty()).then_some(ChType::Variant(alternatives));
            }
            let legacy_keyword = Cell::new(false);
            let alternative_mode = TypeParseMode::Logical(Some(&legacy_keyword));
            let mut alternatives = Vec::with_capacity(parts.len());
            for part in parts {
                let name = part.trim_matches(' ');
                alternatives.push((
                    name,
                    parse_ch_type_depth(name, depth + 1, alternative_mode)?,
                ));
            }
            if let TypeParseMode::Logical(Some(outer)) = mode {
                outer.set(outer.get() || legacy_keyword.get());
            }
            let check_order = legacy_keyword.get();
            let normalized = if check_order {
                let mut named_alternatives = Vec::with_capacity(alternatives.len());
                for (name, ty) in alternatives {
                    let wire_name = format_input_quoted_name(name, depth + 1)?;
                    named_alternatives.push((Some(wire_name), ty));
                }
                normalize_named_variant_alternatives(named_alternatives)
            } else {
                normalize_named_variant_alternatives(
                    alternatives.into_iter().map(|(_, ty)| (None, ty)),
                )
            };
            return normalized.map(ChType::Variant);
        }
    }

    // Dynamic[(max_types=N)]. The server's default is 32 and its canonical
    // name omits the parameter at that value. `Dynamic()` is accepted by the
    // server factory and normalizes to the same bare spelling. The only named
    // parameter is the exact lowercase `max_types`, with a valid range 0..=254
    // because the implicit SharedVariant child occupies Variant's final slot.
    if type_name == "Dynamic" || type_name == "Dynamic()" {
        return Some(ChType::Dynamic { max_types: 32 });
    }
    if let Some(inner) = type_name.strip_prefix("Dynamic(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let (name, value) = inner.split_once('=')?;
            if name.trim() != "max_types" {
                return None;
            }
            let max_types = value.trim().parse::<u8>().ok()?;
            return (max_types <= 254).then_some(ChType::Dynamic { max_types });
        }
    }

    // JSON / JSON(...). The new `DataTypeObject` (confirmed at
    // v26.6.1.1193-stable, `registerDataTypeJSON` / `DataTypeObject::doGetName` /
    // `ParserDataType` ObjectArgumentParser). The server registers it
    // case-insensitively, but `NativeWriter` always emits the canonical `doGetName`
    // spelling, so only the exact `JSON` word and `JSON(...)` prefix are parsed
    // here. Legacy `Object('json')` is unregistered at this tag and is not parsed.
    // Charges one depth level for the JSON node itself; typed-path types recurse
    // at `depth + 1`, so the `MAX_TYPE_DEPTH` cap bounds a hostile nested-JSON
    // header exactly like the container arms.
    if type_name == "JSON" {
        return Some(ChType::Json {
            max_dynamic_paths: JSON_DEFAULT_MAX_DYNAMIC_PATHS,
            max_dynamic_types: JSON_DEFAULT_MAX_DYNAMIC_TYPES,
            typed_paths: Vec::new(),
            skip_paths: Vec::new(),
            skip_regexps: Vec::new(),
        });
    }
    if let Some(inner) = type_name.strip_prefix("JSON(") {
        if let Some(inner) = inner.strip_suffix(')') {
            return parse_json_arguments(inner, depth, mode);
        }
    }

    // Tuple(...). Unnamed (`Tuple(Int32, String)`), named
    // (`Tuple(a Int32, b String)`), and backtick-quoted-name
    // (`Tuple(`a b` Int32)`) forms, per `DataTypeTuple::doGetName` (confirmed at
    // v26.6.1.1193-stable). The inner list cannot be split naively on `,`: an
    // element type may carry commas inside its own parentheses
    // (`Decimal(9, 4)`, a nested `Tuple`), inside an Enum's single-quoted names,
    // or inside a backtick-quoted element name, so the splitter is
    // paren/quote-aware. Each element recurses at depth + 1, so the
    // MAX_TYPE_DEPTH cap bounds a hostile deeply-nested header exactly like the
    // single-child wrappers. `Tuple()` (zero elements) is accepted: it is
    // constructible and emittable, with its own one-byte-per-row wire layout.
    if let Some(inner) = type_name.strip_prefix("Tuple(") {
        if let Some(inner) = inner.strip_suffix(')') {
            return parse_tuple_elements(inner, depth, mode).map(ChType::Tuple);
        }
    }

    // Nested(name1 T1, ...). With `flatten_nested = 0` the server writes this
    // literal spelling and the body is byte-identical to
    // `Array(Tuple(named elements))` (confirmed at v26.6.1.1193-stable,
    // `DataTypeNested.cpp`). Element names are MANDATORY (the server rejects an
    // unnamed element such as `Nested(UInt32)` at parse time), so a field
    // without a name makes the whole header unsupported. Nested-in-container
    // (`Array(Nested(...))`) is grammar-permitted but only INFERRED legal, never
    // test-confirmed; decode is lenient here and accepts it, delegating to the
    // underlying `Array(Tuple(...))` layout (see the type doc). Each element
    // recurses at depth + 1 so the MAX_TYPE_DEPTH cap bounds a hostile
    // deeply-nested header exactly like the Tuple arm.
    if let Some(inner) = type_name.strip_prefix("Nested(") {
        if let Some(inner) = inner.strip_suffix(')') {
            // A `Nested(...)` expands to `Array(Tuple(fields))`, two physical
            // levels above each field, so charge the fields `depth + 2` to match
            // the encoder's `type_depth`. `parse_nested_elements` -> its
            // `parse_tuple_element` adds one more level, so pass `depth + 1` here
            // for the fields to land at `depth + 2` and stay inside the same
            // `MAX_TYPE_DEPTH` bound the physical decode recursion respects.
            return parse_nested_elements(inner, depth + 1, mode).map(ChType::Nested);
        }
    }

    // SimpleAggregateFunction(func[, T]). Pure name decoration over the inner
    // type T (confirmed at v26.6.1.1193-stable,
    // `DataTypeCustomSimpleAggregateFunction.cpp`): the wire bytes are exactly
    // T's. Grammar is `func[(litParams)], T`, where the function-name token may
    // itself contain parentheses (its literal params), so the split is on the
    // FIRST top-level comma after balancing parens, done by the same
    // paren/quote-aware `split_top_level_commas` the Tuple/Map arms use. The
    // function name is validated only for identifier-with-optional-params shape;
    // its params are NOT semantically checked, and the server's function
    // whitelist is deliberately NOT enforced (a server-authored header is
    // trusted and the list grows across versions).
    //
    // Parsed at ANY nesting depth: `SimpleAggregateFunction` is legal inside
    // wrappers and containers, and the server emits the SAF spelling verbatim
    // inside them. Confirmed live at v26.6.1.1193-stable: a Native header for
    // `Tuple(v SimpleAggregateFunction(sum, UInt64))`, `Array(SAF(...))`,
    // `Nullable(SAF(...))`, `LowCardinality(SAF(anyLast, String))`, and
    // `Map(String, SAF(...))` all carry the SAF spelling (hexdump-verified), and
    // the server test `04329_tuple_element_aggregation_reject_nullable_tuple`
    // corroborates it. Wrapper legality delegates to the inner type through
    // `physical_delegate`: `Nullable(SAF(T))` is legal iff `Nullable(T)` is (see
    // `can_be_inside_nullable`), and `LowCardinality`/`Map`-key validity resolve
    // through the delegate the same way. Each SAF level charges one depth (parse
    // inner at `depth + 1`), matching the encoder's `type_depth`, so a hostile
    // chain of SAFs is still bounded by `MAX_TYPE_DEPTH`. Multi-type-arg forms
    // (`SimpleAggregateFunction(f, T1, T2)`) parse server-side but only T1 is
    // physically load-bearing and they are unobserved in practice, so they are
    // rejected.
    if let Some(inner) = type_name.strip_prefix("SimpleAggregateFunction(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let parts = split_top_level_commas(inner.trim_matches(' '))?;
            // Exactly a function name plus one type argument.
            if parts.len() != 2 {
                return None;
            }
            let func = parts[0].trim_matches(' ');
            if !is_simple_aggregate_func_spelling(func) {
                return None;
            }
            let inner_type = parse_ch_type_depth(parts[1].trim_matches(' '), depth + 1, mode)?;
            return Some(ChType::SimpleAggregateFunction {
                func: func.to_string(),
                inner: Box::new(inner_type),
            });
        }
    }

    // AggregateFunction(func[, T]). Unlike SimpleAggregateFunction, this is a
    // real opaque state whose concrete aggregate function owns its row
    // serialization. Native adds no generic length prefix, so parsing is
    // deliberately gated by `aggregate_state_codec`: an unknown function must
    // remain UnsupportedType even for zero rows, otherwise the streaming scan
    // could not locate the next column. At v26.6.1.1193-stable the registered
    // codecs are exact `count`, canonical `nothingUInt64` and `nothingNull`, and
    // exact base `sum` over one plain or Nullable numeric or Enum argument. Each
    // argument is type metadata but still recurses at depth + 1 so hostile
    // nested headers remain bounded by MAX_TYPE_DEPTH.
    //
    // No state version is parsed. The server omits version 0 from canonical
    // names and emits no other version at the pin, so the first token is always
    // the function name. A versioned spelling like `AggregateFunction(2, sum,
    // UInt64)` treats `2` as an unknown function name and parse-rejects cleanly
    // (`UnsupportedType`); the explicit `AggregateFunction(0, count)` spelling,
    // which the server never emits, is likewise rejected rather than accepted.
    // Versioning is reintroduced with the first confirmed versioned codec.
    if let Some(inner) = type_name.strip_prefix("AggregateFunction(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let parts = split_top_level_commas(inner.trim_matches(' '))?;
            let function = parts.first()?.trim_matches(' ');
            if function.is_empty() {
                return None;
            }

            let mut arguments = Vec::with_capacity(parts.len() - 1);
            for argument in &parts[1..] {
                arguments.push(parse_ch_type_depth(
                    argument.trim_matches(' '),
                    depth + 1,
                    mode,
                )?);
            }

            let ch_type = ChType::AggregateFunction {
                function: function.to_string(),
                arguments,
            };
            return (unsupported_header_type_name(&ch_type).is_none()).then_some(ch_type);
        }
    }

    // Map(K, V). Always exactly the two type arguments (`DataTypeMap::doGetName`,
    // confirmed at v26.6.1.1193-stable); the nested tuple's "keys"/"values" names
    // never appear in the type string. Split on the top-level comma with the same
    // paren/quote-aware splitter the Tuple arm uses, since either argument can
    // carry commas (`Decimal(9, 4)`, a nested `Map`/`Tuple`, an Enum). Key-type
    // legality (no `Nullable` or `LowCardinality(Nullable(...))` keys) is
    // enforced by `validate_header_type` at header-read time, not here, so the
    // encoder's round-trip check and the decoder agree on what parses.
    if let Some(inner) = type_name.strip_prefix("Map(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let parts = split_top_level_commas(inner.trim_matches(' '))?;
            if parts.len() != 2 {
                return None;
            }
            let key = parse_ch_type_depth(parts[0].trim_matches(' '), depth + 1, mode)?;
            let value = parse_ch_type_depth(parts[1].trim_matches(' '), depth + 1, mode)?;
            return Some(ChType::Map(Box::new(key), Box::new(value)));
        }
    }

    // QBit(T, N). DataTypeQBit::create accepts exactly two arguments. T is one
    // of the three floating-point types below (including the aliases accepted
    // by DataTypeFactory), and N is a positive UInt64 literal. The server's
    // canonical Native header always spells the resolved element type and uses
    // comma-space separation, which Display reproduces.
    if let Some(inner) = type_name.strip_prefix("QBit(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let parts = split_top_level_commas(inner.trim_matches(' '))?;
            if parts.len() != 2 {
                return None;
            }
            let element_name = parts[0].trim_matches(' ');
            let element_type = if element_name == "BFloat16" {
                QBitElementType::BFloat16
            } else if element_name == "Float32"
                || ["FLOAT", "REAL", "SINGLE"]
                    .iter()
                    .any(|alias| element_name.eq_ignore_ascii_case(alias))
            {
                QBitElementType::Float32
            } else if element_name == "Float64"
                || ["DOUBLE", "DOUBLE PRECISION"]
                    .iter()
                    .any(|alias| element_name.eq_ignore_ascii_case(alias))
            {
                QBitElementType::Float64
            } else {
                return None;
            };
            let dimension = parts[1].trim_matches(' ').parse::<u64>().ok()?;
            let dimension = usize::try_from(dimension).ok()?;
            if !(1..=QBIT_MAX_DIMENSION).contains(&dimension) {
                return None;
            }
            return Some(ChType::QBit {
                element_type,
                dimension,
            });
        }
    }

    // FixedString(N). N must be positive: the server rejects FixedString(0) at
    // table-creation time, and a zero width cannot be represented in the
    // contiguous `width * num_rows` buffer (row count would be unrecoverable),
    // so treat it as unsupported rather than decode an inconsistent column.
    if let Some(n_str) = type_name.strip_prefix("FixedString(") {
        if let Some(n_str) = n_str.strip_suffix(')') {
            if let Ok(n) = n_str.trim().parse::<usize>() {
                if n > 0 {
                    return Some(ChType::FixedString(n));
                }
            }
        }
    }

    // Time64(P). The server's canonical Native header always includes the
    // precision and never carries a timezone. Although the type factory accepts
    // a bare Time64 as an input shorthand for precision 3, it normalizes that
    // input to Time64(3), so the wire parser accepts only the emitted form.
    // P is one decimal digit because the supported range is exactly 0..=9.
    if let Some(inner) = type_name.strip_prefix("Time64(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let bytes = inner.as_bytes();
            if bytes.len() == 1 && bytes[0].is_ascii_digit() {
                return Some(ChType::Time64 {
                    precision: bytes[0] - b'0',
                });
            }
            return None;
        }
    }

    // DateTime64(P) and DateTime64(P, '<tz>'). Checked before the DateTime(
    // prefix so a DateTime64(...) string never falls into the DateTime arm.
    if let Some(inner) = type_name.strip_prefix("DateTime64(") {
        if let Some(inner) = inner.strip_suffix(')') {
            // Inner is "P" or "P, '<tz>'". Split on the first comma into the
            // precision and the optional timezone.
            let (precision_str, timezone) = match inner.split_once(',') {
                Some((p, tz)) => (p.trim(), Some(strip_quotes(tz.trim()).to_string())),
                None => (inner.trim(), None),
            };
            // Precision must be a valid DateTime64 scale (0..=9); anything else
            // surfaces as UnsupportedType rather than a wrong decode.
            return match precision_str.parse::<u8>() {
                Ok(precision) if precision <= 9 => Some(ChType::DateTime64 {
                    precision,
                    timezone,
                }),
                _ => None,
            };
        }
    }

    // Enum8(...) / Enum16(...). The server always emits the concrete keyword
    // with explicit values, never a bare `Enum(...)`, so only these two
    // spellings are parsed. The inner `'name' = value, ...` list is walked by a
    // quote-aware parser (`parse_enum_variants`) because a name can contain `,`
    // and `=` unescaped. An out-of-range value or any syntax error returns None
    // (UnsupportedType) rather than panicking on this untrusted string.
    if let Some(inner) = type_name.strip_prefix("Enum8(") {
        if let Some(inner) = inner.strip_suffix(')') {
            return parse_enum_variants::<i8>(inner).map(|variants| ChType::Enum8 { variants });
        }
    }
    if let Some(inner) = type_name.strip_prefix("Enum16(") {
        if let Some(inner) = inner.strip_suffix(')') {
            return parse_enum_variants::<i16>(inner).map(|variants| ChType::Enum16 { variants });
        }
    }

    // Decimal(P, S). The server always emits the canonical `Decimal(P, S)` form
    // on the wire via `DataTypeDecimal::doGetName` (comma-space, both fields
    // present), never `Decimal32(S)`/`Decimal64(S)`/etc., so only this spelling
    // is parsed (mirroring the decision to accept only `Enum8(`/`Enum16(`). The
    // byte width is derived from P, not carried in the per-row data. Any
    // out-of-range P/S or non-numeric field surfaces as None (UnsupportedType);
    // the type string is untrusted, so this never panics.
    if let Some(inner) = type_name.strip_prefix("Decimal(") {
        if let Some(inner) = inner.strip_suffix(')') {
            if let Some((p_str, s_str)) = inner.split_once(',') {
                let precision = p_str.trim().parse::<u8>().ok()?;
                let scale = s_str.trim().parse::<u8>().ok()?;
                // Constraint (server `DataTypeDecimal`): 1 <= P <= 76 and
                // 0 <= S <= P. The byte width follows from P.
                let bits = decimal_bits_from_precision(precision)?;
                if scale > precision {
                    return None;
                }
                return Some(ChType::Decimal {
                    precision,
                    scale,
                    bits,
                });
            }
            // Missing comma: not the canonical `Decimal(P, S)` the server emits.
            return None;
        }
    }

    // DateTime('<tz>'). The bare DateTime is handled by the exact-match block
    // below. Only the parameterized, timezone-carrying form reaches here.
    if let Some(inner) = type_name.strip_prefix("DateTime(") {
        if let Some(inner) = inner.strip_suffix(')') {
            let timezone = strip_quotes(inner.trim()).to_string();
            return Some(ChType::DateTime {
                timezone: Some(timezone),
            });
        }
    }

    match type_name {
        // `DataTypeNothing` is registered under this exact case-sensitive
        // canonical name, with no alias.
        "Nothing" => Some(ChType::Nothing),
        "Bool" | "Boolean" => Some(ChType::Bool),
        "Int8" => Some(ChType::Int8),
        "Int16" => Some(ChType::Int16),
        "Int32" => Some(ChType::Int32),
        "Int64" => Some(ChType::Int64),
        "UInt8" => Some(ChType::UInt8),
        "UInt16" => Some(ChType::UInt16),
        "UInt32" => Some(ChType::UInt32),
        "UInt64" => Some(ChType::UInt64),
        "Float32" => Some(ChType::Float32),
        "Float64" => Some(ChType::Float64),
        // Registered under this exact case-sensitive name by
        // `registerDataTypeNumbers`; the server exposes no alias.
        "BFloat16" => Some(ChType::BFloat16),
        // Wide integers. The server emits exactly these case-sensitive spellings
        // (no parameters, no aliases) via `DataTypeNumber<T>::doGetName`.
        "Int128" => Some(ChType::Int128),
        "UInt128" => Some(ChType::UInt128),
        "Int256" => Some(ChType::Int256),
        "UInt256" => Some(ChType::UInt256),
        "Date" => Some(ChType::Date),
        "Date32" => Some(ChType::Date32),
        "DateTime" => Some(ChType::DateTime { timezone: None }),
        "Time" => Some(ChType::Time),
        // DataTypeInterval::doGetName emits these 11 exact case-sensitive
        // spellings, one per IntervalKind. There are no parameters or aliases.
        "IntervalYear" => Some(ChType::Interval(IntervalKind::Year)),
        "IntervalQuarter" => Some(ChType::Interval(IntervalKind::Quarter)),
        "IntervalMonth" => Some(ChType::Interval(IntervalKind::Month)),
        "IntervalWeek" => Some(ChType::Interval(IntervalKind::Week)),
        "IntervalDay" => Some(ChType::Interval(IntervalKind::Day)),
        "IntervalHour" => Some(ChType::Interval(IntervalKind::Hour)),
        "IntervalMinute" => Some(ChType::Interval(IntervalKind::Minute)),
        "IntervalSecond" => Some(ChType::Interval(IntervalKind::Second)),
        "IntervalMillisecond" => Some(ChType::Interval(IntervalKind::Millisecond)),
        "IntervalMicrosecond" => Some(ChType::Interval(IntervalKind::Microsecond)),
        "IntervalNanosecond" => Some(ChType::Interval(IntervalKind::Nanosecond)),
        "String" => Some(ChType::String),
        "UUID" => Some(ChType::Uuid),
        "IPv4" => Some(ChType::Ipv4),
        "IPv6" => Some(ChType::Ipv6),
        // Geometry is a custom fixed name over a seven-alternative Variant. The
        // exact uppercase `GEOMETRY` spelling is a case-sensitive MySQL input
        // alias registered by the server; both normalize to the canonical
        // `Geometry` header. Lowercase `geometry` remains unsupported. Charge
        // the complete Variant + MultiPolygon depth even though the token is a
        // leaf in this parser.
        "Geometry" | "GEOMETRY" => geometry_within_depth(depth),
        // Geo aliases. The server registers these case-sensitive with no
        // aliases and emits the bare spelling in the header (never the expanded
        // `Array(Tuple(...))` form); a wrong-case `point` is not a geo type and
        // falls through to `None` (`DataTypeCustomGeo`, confirmed at
        // v26.8.1.2041-lts). A geo token is a leaf here but expands to a fixed
        // `Tuple`/`Array`-of-`Float64` nesting, so `geo_within_depth` charges its
        // expansion depth against `MAX_TYPE_DEPTH`, keeping the decode cap aligned
        // with the encoder's `type_depth` (a geo-tipped header that decodes is
        // always re-encodable).
        "Point" => geo_within_depth(GeoKind::Point, depth),
        "Ring" => geo_within_depth(GeoKind::Ring, depth),
        "LineString" => geo_within_depth(GeoKind::LineString, depth),
        "MultiLineString" => geo_within_depth(GeoKind::MultiLineString, depth),
        "Polygon" => geo_within_depth(GeoKind::Polygon, depth),
        "MultiPolygon" => geo_within_depth(GeoKind::MultiPolygon, depth),
        "MultiPoint" => geo_within_depth(GeoKind::MultiPoint, depth),
        _ => None,
    }
}

/// Accept a geo alias only if its physical expansion, added to the current
/// nesting `depth`, stays within [`MAX_TYPE_DEPTH`].
///
/// A geo token is a leaf in the parser, but it expands to a fixed
/// `Tuple`/`Array`-of-`Float64` nesting ([`GeoKind::expansion_depth`]) that the
/// physical decode recurses through and that the encoder's `type_depth` counts.
/// Charging that expansion here keeps decode-accept and encode-accept in exact
/// agreement at the cap: a geo-tipped chain the decoder accepts is always
/// re-encodable, and one it rejects the encoder rejects too.
fn geo_within_depth(kind: GeoKind, depth: usize) -> Option<ChType> {
    if depth + kind.expansion_depth() > MAX_TYPE_DEPTH {
        return None;
    }
    Some(ChType::Geo(kind))
}

/// Accept `Geometry` only when its physical Variant and deepest geo child stay
/// within [`MAX_TYPE_DEPTH`].
fn geometry_within_depth(depth: usize) -> Option<ChType> {
    if depth + GEOMETRY_EXPANSION_DEPTH > MAX_TYPE_DEPTH {
        return None;
    }
    Some(ChType::Geometry)
}

/// Whether `inner` may sit directly inside `Nullable`, the server's
/// `IDataType::canBeInsideNullable()` (confirmed at v26.6.1.1193-stable): a
/// `Nullable`, `LowCardinality`, `Array`, or `Map` cannot, while a `Tuple` and
/// the scalars can.
///
/// Name-decoration aliases resolve through [`ChType::physical_delegate`] so the
/// physical type that actually governs is checked: `Nullable(SimpleAggregateFunction(T))`
/// is legal iff `Nullable(T)` is, `Nullable(Point)` is legal (Point is a Tuple),
/// and `Nullable(Ring)`/`Nullable(Nested(...))` are not (both expand to an
/// Array). The recursion is bounded by the parsed type depth, so it cannot run
/// away on untrusted input.
fn can_be_inside_nullable(inner: &ChType) -> bool {
    if let Some(under) = inner.physical_delegate_ref() {
        return can_be_inside_nullable(under.as_ref());
    }
    !matches!(
        inner,
        ChType::Nullable(_)
            | ChType::LowCardinality(_)
            | ChType::Array(_)
            | ChType::Map(..)
            | ChType::Variant(_)
            | ChType::Dynamic { .. }
            | ChType::AggregateFunction { .. }
    )
}

/// Return the first server-invalid or decoder-unsupported type shape nested in
/// `ch_type`, rendered the same way a Native header spells it.
///
/// Parsing and semantic type construction are deliberately separate in this
/// crate: for example, `LowCardinality(Decimal(9, 4))` and a `Map` with a
/// nullable key are grammatically well-formed but server-invalid. Aggregate
/// function arguments are metadata rather than nested column bodies, but the
/// server still constructs each argument type while resolving the function, so
/// this single walk covers them too.
///
/// This is the one owner of type-string legality for both directions: decode's
/// `validate_header_type` and encode's `validate_column` both run it, so nested
/// semantic restrictions (`LowCardinality` inners, `Map` keys, `Tuple` element
/// names, registered aggregate codecs) are enforced in exactly one place.
/// `Tuple` element-name legality is checked uniformly, not just inside aggregate
/// arguments: the server cannot construct a tuple with mixed, empty, reserved
/// `null`, or duplicate names, so such a header is unsupported wherever it
/// appears. Unnamed tuples remain valid.
pub(crate) fn unsupported_header_type_name(ch_type: &ChType) -> Option<String> {
    unsupported_type_name::<false>(ch_type)
}

pub(crate) fn unsupported_encode_header_type_name(ch_type: &ChType) -> Option<String> {
    unsupported_type_name::<true>(ch_type)
}

fn unsupported_type_name<const ENCODE: bool>(ch_type: &ChType) -> Option<String> {
    // Geometry is one fixed, server-defined Variant with no user-supplied
    // alternatives. Its parser and depth gate already establish the complete
    // shape, so avoid normalizing seven known-canonical alternatives into a
    // temporary BTreeMap on every small-block scan and decode validation.
    if matches!(ch_type, ChType::Geometry) {
        return None;
    }
    if let Some(under) = ch_type.physical_delegate_ref() {
        return unsupported_type_name::<ENCODE>(under.as_ref());
    }

    match ch_type {
        ChType::LowCardinality(inner) => {
            let (_, dict_value_type) = low_cardinality_dict_value_type(inner);
            (!is_low_cardinality_inner(dict_value_type))
                .then(|| format!("LowCardinality({dict_value_type})"))
        }
        // Wrapper legality is enforced by the parser's Nullable arm. Recurse
        // only for nested semantic restrictions so existing encode error
        // classification for a caller-built illegal outer wrapper stays with
        // the type-string round-trip check.
        ChType::Nullable(inner) | ChType::Array(inner) => unsupported_type_name::<ENCODE>(inner),
        ChType::Tuple(elements) => {
            if !is_valid_tuple_element_names(elements) {
                Some(ch_type.to_string())
            } else {
                elements
                    .iter()
                    .find_map(|(_, element_type)| unsupported_type_name::<ENCODE>(element_type))
            }
        }
        ChType::Map(key, value) => {
            if !is_valid_map_key_type(key) {
                Some(ch_type.to_string())
            } else {
                unsupported_type_name::<ENCODE>(key)
                    .or_else(|| unsupported_type_name::<ENCODE>(value))
            }
        }
        ChType::Variant(alternatives) => {
            if !(1..=u8::MAX as usize).contains(&alternatives.len())
                || alternatives
                    .iter()
                    .any(|ty| resolves_to_nothing(ty) || !is_valid_variant_alternative(ty))
            {
                return Some(ch_type.to_string());
            }
            if ENCODE {
                let mut names = std::collections::HashSet::with_capacity(alternatives.len());
                if alternatives
                    .iter()
                    .any(|ty| !names.insert(ty.canonical_sort_name()))
                {
                    return Some(ch_type.to_string());
                }
            }
            alternatives
                .iter()
                .find_map(unsupported_type_name::<ENCODE>)
        }
        ChType::AggregateFunction { arguments, .. } => {
            if aggregate_state_codec(ch_type).is_none() {
                Some(ch_type.to_string())
            } else {
                arguments.iter().find_map(unsupported_type_name::<ENCODE>)
            }
        }
        // A `JSON` header is unsupported if a parameter is past the server's
        // construction limits, or if any typed-path type is unsupported. The
        // dynamic paths and skip entries carry no nested types, and the sorted
        // canonical form is enforced separately by the encode round-trip check.
        ChType::Json {
            max_dynamic_paths,
            max_dynamic_types,
            typed_paths,
            ..
        } => {
            if *max_dynamic_paths > JSON_MAX_DYNAMIC_PATHS
                || *max_dynamic_types > JSON_MAX_DYNAMIC_TYPES
                || typed_paths.len() > JSON_MAX_TYPED_PATHS
            {
                Some(ch_type.to_string())
            } else {
                typed_paths
                    .iter()
                    .find_map(|(_, ty)| unsupported_type_name::<ENCODE>(ty))
            }
        }
        _ => None,
    }
}

/// Render a validated alternative for the legacy order check.
fn format_input_quoted_name(type_name: &str, depth: usize) -> Option<String> {
    format_input_quoted_parts(type_name, depth).map(|(_, quoted, _)| quoted)
}

/// Return the canonical sort key, the name with input quoting, and whether
/// the type resolves to `Nothing`. Build both names in one traversal so a
/// nested Variant never re-enters the logical parser to get its sort key.
fn format_input_quoted_parts(type_name: &str, depth: usize) -> Option<(String, String, bool)> {
    if depth > MAX_TYPE_DEPTH {
        return None;
    }
    let leaf = || {
        let ty = parse_ch_type_depth(type_name, depth, TypeParseMode::Logical(None))?;
        let name = ty.canonical_sort_name();
        Some((name.clone(), name, resolves_to_nothing(&ty)))
    };
    let Some((head, inner)) = type_name.strip_suffix(')').and_then(|s| s.split_once('(')) else {
        return leaf();
    };
    let inner = inner.trim_matches(' ');
    let mut canon_args = Vec::new();
    let mut quoted_args = Vec::new();
    match head {
        "Nullable" | "LowCardinality" | "Array" => {
            let (c, q, _) = format_input_quoted_parts(inner, depth + 1)?;
            return Some((format!("{head}({c})"), format!("{head}({q})"), false));
        }
        "Variant" => {
            let parts = split_top_level_commas(inner)?;
            if parts.len() > u8::MAX as usize {
                return None;
            }
            // Sort by the canonical key, even when the input quotes a field
            // differently. As in the logical parser, the last duplicate wins.
            let mut members = BTreeMap::new();
            for part in parts {
                let (c, q, is_nothing) =
                    format_input_quoted_parts(part.trim_matches(' '), depth + 1)?;
                if is_nothing {
                    continue;
                }
                members.insert(c, q);
            }
            if members.is_empty() {
                return None;
            }
            (canon_args, quoted_args) = members.into_iter().unzip();
        }
        "Tuple" | "Nested" => {
            if inner.is_empty() {
                return (head == "Tuple").then(|| ("Tuple()".into(), "Tuple()".into(), false));
            }
            // Nested expands to Array(Tuple(...)).
            let field_depth = depth + if head == "Nested" { 2 } else { 1 };
            for part in split_top_level_commas(inner)? {
                let part = part.trim_matches(' ');
                if part.starts_with('`') {
                    let mut pos = 1;
                    let name = parse_back_quoted_name(part.as_bytes(), &mut pos)?;
                    let rest = part.get(pos..)?.trim_matches(' ');
                    let (c, q, _) = format_input_quoted_parts(rest, field_depth)?;
                    let name = format_back_quoted_if_need(&name);
                    canon_args.push(format!("{name} {c}"));
                    quoted_args.push(format!("{name} {q}"));
                } else if let Some((first, rest)) = part
                    .split_once(' ')
                    .filter(|(first, _)| crate::schema::is_ascii_identifier(first))
                {
                    let (c, q, _) = format_input_quoted_parts(rest.trim_matches(' '), field_depth)?;
                    canon_args.push(format!("{} {c}", format_back_quoted_if_need(first)));
                    quoted_args.push(format!("{first} {q}"));
                } else if head == "Tuple" {
                    let (c, q, _) = format_input_quoted_parts(part, field_depth)?;
                    canon_args.push(c);
                    quoted_args.push(q);
                } else {
                    return None;
                }
            }
        }
        "SimpleAggregateFunction" | "AggregateFunction" => {
            let parts = split_top_level_commas(inner)?;
            let (func, types) = parts.split_first()?;
            let func = func.trim_matches(' ');
            if func.is_empty() || (head == "SimpleAggregateFunction" && types.len() != 1) {
                return None;
            }
            // Literal function parameters are opaque, even if they look like types.
            if head == "SimpleAggregateFunction" {
                let (c, q, is_nothing) =
                    format_input_quoted_parts(types[0].trim_matches(' '), depth + 1)?;
                return Some((
                    format!("{head}({func}, {c})"),
                    format!("{head}({func}, {q})"),
                    is_nothing,
                ));
            }
            canon_args.push(func.to_string());
            quoted_args.push(func.to_string());
            for ty in types {
                let (c, q, _) = format_input_quoted_parts(ty.trim_matches(' '), depth + 1)?;
                canon_args.push(c);
                quoted_args.push(q);
            }
        }
        "Map" => {
            let parts = split_top_level_commas(inner)?;
            if parts.len() != 2 {
                return None;
            }
            for part in parts {
                let (c, q, _) = format_input_quoted_parts(part.trim_matches(' '), depth + 1)?;
                canon_args.push(c);
                quoted_args.push(q);
            }
        }
        "JSON" => {
            if inner.is_empty() {
                return Some(("JSON".into(), "JSON".into(), false));
            }
            let mut max_types = None;
            let mut max_paths = None;
            let mut typed_paths = BTreeMap::new();
            let mut skip_paths = BTreeMap::new();
            let mut skip_regexps = Vec::new();
            for part in split_top_level_commas(inner)? {
                let part = part.trim_matches(' ');
                if let Some(value) = json_named_argument(part, "max_dynamic_types") {
                    let value = value.parse::<u8>().ok()?;
                    if value > JSON_MAX_DYNAMIC_TYPES || max_types.replace(value).is_some() {
                        return None;
                    }
                } else if let Some(value) = json_named_argument(part, "max_dynamic_paths") {
                    let value = value.parse::<u32>().ok()?;
                    if value > JSON_MAX_DYNAMIC_PATHS || max_paths.replace(value).is_some() {
                        return None;
                    }
                } else if let Some(regex) = part.strip_prefix("SKIP REGEXP ") {
                    skip_regexps.push(parse_single_quoted_literal(regex.trim_matches(' '))?);
                } else if let Some(path) = part.strip_prefix("SKIP ") {
                    let path = path.trim_matches(' ');
                    let parsed_path = parse_json_path_token(path)?;
                    let keep_bare =
                        !path.starts_with('`') && crate::schema::is_ascii_identifier(&parsed_path);
                    skip_paths.insert(parsed_path, keep_bare);
                } else {
                    let (path, rest) = split_json_typed_path(part)?;
                    let keep_bare = !part.starts_with('`')
                        && crate::schema::is_ascii_identifier(&path)
                        && !path.eq_ignore_ascii_case("skip");
                    let (c, q, _) = format_input_quoted_parts(rest, depth + 1)?;
                    if typed_paths.insert(path, (keep_bare, c, q)).is_some()
                        || typed_paths.len() > JSON_MAX_TYPED_PATHS
                    {
                        return None;
                    }
                }
            }
            if let Some(v) = max_types.filter(|&v| v != JSON_DEFAULT_MAX_DYNAMIC_TYPES) {
                canon_args.push(format!("max_dynamic_types={v}"));
            }
            if let Some(v) = max_paths.filter(|&v| v != JSON_DEFAULT_MAX_DYNAMIC_PATHS) {
                canon_args.push(format!("max_dynamic_paths={v}"));
            }
            quoted_args.clone_from(&canon_args);
            for (path, (keep_bare, c, q)) in typed_paths {
                let canon_name = if path.eq_ignore_ascii_case("skip") {
                    format!("`{path}`")
                } else {
                    format_back_quoted_if_need(&path)
                };
                let quoted_name = if keep_bare { path } else { canon_name.clone() };
                canon_args.push(format!("{canon_name} {c}"));
                quoted_args.push(format!("{quoted_name} {q}"));
            }
            for (path, keep_bare) in skip_paths {
                let canon_name = format_back_quoted_if_need(&path);
                let quoted_name = if keep_bare { path } else { canon_name.clone() };
                canon_args.push(format!("SKIP {canon_name}"));
                quoted_args.push(format!("SKIP {quoted_name}"));
            }
            skip_regexps.sort_unstable();
            for regex in skip_regexps {
                let arg = format!("SKIP REGEXP '{}'", crate::schema::escape_enum_name(&regex));
                canon_args.push(arg.clone());
                quoted_args.push(arg);
            }
            if canon_args.is_empty() {
                return Some(("JSON".into(), "JSON".into(), false));
            }
        }
        _ => return leaf(),
    }
    Some((
        format!("{head}({})", canon_args.join(", ")),
        format!("{head}({})", quoted_args.join(", ")),
        false,
    ))
}

fn format_back_quoted_if_need(name: &str) -> String {
    struct Identifier<'a>(&'a str);

    impl std::fmt::Display for Identifier<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            crate::schema::back_quote_if_need(f, self.0)
        }
    }

    Identifier(name).to_string()
}

/// Sort and deduplicate a Variant declaration by full canonical type names.
fn normalize_named_variant_alternatives(
    alternatives: impl IntoIterator<Item = (Option<String>, ChType)>,
) -> Option<Vec<ChType>> {
    use std::collections::btree_map::Entry;

    let mut canonical = BTreeMap::new();
    let mut check_order = false;
    for (wire_name, alternative) in alternatives {
        // The server's `DataTypeVariant` constructor drops an alternative via
        // `isNothing(type)`, which tests the PHYSICAL type id, not the decorated
        // name. `SimpleAggregateFunction` is a pure name decoration
        // (`DataTypeCustomSimpleAggregateFunction`), so `SAF(anyLast, Nothing)`
        // is physically `Nothing` and is dropped here too. Resolving the
        // `physical_delegate` chain to its physical root before the check
        // (mirroring how `is_valid_variant_alternative` recurses through
        // delegates) keeps our discriminator order in agreement with the
        // server's. Only the drop test resolves the delegate. The server's
        // map key is `getName()`, which keeps the decoration.
        if resolves_to_nothing(&alternative) {
            continue;
        }
        if !is_valid_variant_alternative(&alternative) {
            return None;
        }
        let canonical_name = alternative.canonical_sort_name();
        check_order |= wire_name
            .as_deref()
            .is_some_and(|name| name != canonical_name);
        match canonical.entry(canonical_name) {
            Entry::Vacant(entry) => {
                entry.insert((wire_name, alternative));
            }
            Entry::Occupied(mut entry) if entry.get().0 == wire_name => {
                entry.get_mut().1 = alternative;
            }
            Entry::Occupied(_) => return None,
        }
    }
    if !(1..=u8::MAX as usize).contains(&canonical.len()) {
        return None;
    }
    // Different quoting can change which alternative a wire discriminator names.
    if check_order {
        let mut previous = None;
        for (canonical_name, (wire_name, _)) in &canonical {
            let name = wire_name.as_deref().unwrap_or(canonical_name.as_str());
            if previous.is_some_and(|prev| prev >= name) {
                return None;
            }
            previous = Some(name);
        }
    }
    Some(canonical.into_values().map(|(_, ty)| ty).collect())
}

/// Whether `alternative`'s physical type is `Nothing` after resolving every
/// name-decoration delegate ([`ChType::physical_delegate`]).
///
/// This is the drop test the server's `DataTypeVariant` applies via
/// `isNothing(type)` on the physical type id, so `SimpleAggregateFunction`
/// (and any chained decoration) over `Nothing` resolves to `true`. The
/// recursion is bounded by the parsed type depth, so it cannot run away on
/// untrusted input.
pub(crate) fn resolves_to_nothing(alternative: &ChType) -> bool {
    match alternative.physical_delegate_ref() {
        Some(under) => resolves_to_nothing(under.as_ref()),
        None => matches!(alternative, ChType::Nothing),
    }
}

/// Whether one immediate Variant alternative satisfies the server constructor.
pub(crate) fn is_valid_variant_alternative(alternative: &ChType) -> bool {
    if let Some(under) = alternative.physical_delegate_ref() {
        return is_valid_variant_alternative(under.as_ref());
    }
    match alternative {
        ChType::Nullable(_) | ChType::Variant(_) | ChType::Dynamic { .. } => false,
        ChType::LowCardinality(inner) => !low_cardinality_dict_value_type(inner).0,
        _ => true,
    }
}

/// Whether Tuple element names satisfy the server's construction rules.
///
/// An unnamed tuple is legal, as is a fully named tuple. Mixed named/unnamed
/// elements, an empty or exact-lowercase `null` name, and duplicates are
/// rejected by `DataTypeTuple::checkTupleNames` at v26.6.1.1193-stable.
pub(crate) fn is_valid_tuple_element_names(elements: &[(Option<String>, ChType)]) -> bool {
    let named = elements.iter().filter(|(name, _)| name.is_some()).count();
    if named != 0 && named != elements.len() {
        return false;
    }
    if elements
        .iter()
        .any(|(name, _)| matches!(name.as_deref(), Some("") | Some("null")))
    {
        return false;
    }

    // O(n^2) over names. Tuples are small, and this runs once per declared
    // type, never per row.
    !elements.iter().enumerate().any(|(i, (name, _))| {
        name.is_some() && elements[..i].iter().any(|(other, _)| other == name)
    })
}

/// Parse the element list of a `Nested(...)` type string into `(name, type)`
/// pairs, preserving declaration order.
///
/// Names are mandatory, so an unnamed element (`Nested(UInt32)`) or an empty
/// list (`Nested()`) returns `None` (-> `UnsupportedType`); the server rejects
/// both at parse time. The list is split on top-level commas with the same
/// paren/quote-aware splitter the Tuple arm uses, and each element is parsed by
/// [`parse_tuple_element`] at `depth + 1`. The parser itself accepts an empty
/// name, the reserved lowercase `null`, or duplicate names as written (they
/// round-trip through `Display`), but `unsupported_header_type_name` enforces
/// `checkTupleNames` uniformly, so both decode header validation and encode
/// reject those shapes (via the Tuple delegation).
fn parse_nested_elements(
    inner: &str,
    depth: usize,
    mode: TypeParseMode<'_>,
) -> Option<Vec<(String, ChType)>> {
    let trimmed = inner.trim_matches(' ');
    if trimmed.is_empty() {
        return None;
    }
    let parts = split_top_level_commas(trimmed)?;
    let mut fields = Vec::with_capacity(parts.len());
    for part in parts {
        let (name, ch_type) = parse_tuple_element(part.trim_matches(' '), depth, mode)?;
        // Nested elements must be named; an unnamed one is a parse error.
        let name = name?;
        fields.push((name, ch_type));
    }
    Some(fields)
}

/// Parse the argument list of a `JSON(...)` type string into a
/// [`ChType::Json`], canonicalizing to the server's `doGetName` order.
///
/// The list is split on top-level commas ([`split_top_level_commas`], which
/// already protects parenthesized type arguments, single-quoted `SKIP REGEXP`
/// literals, and backtick-quoted paths), and each part is classified in this
/// order: the named parameters `max_dynamic_types=M` / `max_dynamic_paths=N`
/// (both distinguished by the literal `=`, with optional spaces around it, so a
/// typed path merely named `max_dynamic_types` still parses as a path), then
/// `SKIP REGEXP '<regex>'`
/// (checked before the bare `SKIP` since it shares the prefix), then `SKIP
/// <path>`, then a typed path `<path> <TypeName>`. Duplicate parameters, a typed
/// path that repeats a name, or any value past the server's construction limits
/// (`max_dynamic_paths` <= 10000, `max_dynamic_types` <= 254, typed paths <=
/// 1000) return `None` (-> `UnsupportedType`). Typed and skip paths are sorted.
/// Skip regexps keep their wire order and duplicates. SQL declarations sort
/// regexps like `createObject` in `DataTypeObject.cpp` at v26.3.77.6-lts and
/// v26.8.1.2041-lts.
fn parse_json_arguments(inner: &str, depth: usize, mode: TypeParseMode<'_>) -> Option<ChType> {
    let mut max_dynamic_paths = JSON_DEFAULT_MAX_DYNAMIC_PATHS;
    let mut max_dynamic_types = JSON_DEFAULT_MAX_DYNAMIC_TYPES;
    let mut seen_max_paths = false;
    let mut seen_max_types = false;
    let mut typed_paths: Vec<(String, ChType)> = Vec::new();
    let mut skip_paths: Vec<String> = Vec::new();
    let mut skip_regexps: Vec<String> = Vec::new();

    let trimmed = inner.trim_matches(' ');
    // `JSON()` is not a spelling the server emits (it drops the parens when
    // every parameter is default), but accept an empty list as the default JSON
    // rather than rejecting a harmless header.
    if !trimmed.is_empty() {
        for part in split_top_level_commas(trimmed)? {
            let part = part.trim_matches(' ');
            if let Some(value) = json_named_argument(part, "max_dynamic_types") {
                if seen_max_types {
                    return None;
                }
                seen_max_types = true;
                max_dynamic_types = value.parse::<u8>().ok()?;
                if max_dynamic_types > JSON_MAX_DYNAMIC_TYPES {
                    return None;
                }
            } else if let Some(value) = json_named_argument(part, "max_dynamic_paths") {
                if seen_max_paths {
                    return None;
                }
                seen_max_paths = true;
                max_dynamic_paths = value.parse::<u32>().ok()?;
                if max_dynamic_paths > JSON_MAX_DYNAMIC_PATHS {
                    return None;
                }
            } else if let Some(regex) = part.strip_prefix("SKIP REGEXP ") {
                skip_regexps.push(parse_single_quoted_literal(regex.trim_matches(' '))?);
            } else if let Some(path) = part.strip_prefix("SKIP ") {
                skip_paths.push(parse_json_path_token(path.trim_matches(' '))?);
            } else {
                let (path, rest) = split_json_typed_path(part)?;
                typed_paths.push((path, parse_ch_type_depth(rest, depth + 1, mode)?));
            }
        }
    }

    if typed_paths.len() > JSON_MAX_TYPED_PATHS {
        return None;
    }
    // Canonicalize: sort by path and reject a repeated typed-path name.
    typed_paths.sort_by(|left, right| left.0.cmp(&right.0));
    if typed_paths.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return None;
    }
    skip_paths.sort();
    skip_paths.dedup();
    if !matches!(mode, TypeParseMode::Wire) {
        skip_regexps.sort_unstable();
    }

    Some(ChType::Json {
        max_dynamic_paths,
        max_dynamic_types,
        typed_paths,
        skip_paths,
        skip_regexps,
    })
}

/// Match one `JSON` named parameter `name=value`, with optional spaces around
/// the `=`, returning the trimmed value. `None` when `part` does not start with
/// `name` followed by `=` (so a typed path merely named `name` falls through to
/// the path parser).
fn json_named_argument<'a>(part: &'a str, name: &str) -> Option<&'a str> {
    part.strip_prefix(name)?
        .trim_start_matches(' ')
        .strip_prefix('=')
        .map(|value| value.trim_matches(' '))
}

/// Split a JSON typed path into its decoded path and the remaining type name.
/// A bare path may contain dots. A backtick-quoted path may also contain spaces.
fn split_json_typed_path(part: &str) -> Option<(String, &str)> {
    let (path, rest) = if part.starts_with('`') {
        let mut pos = 1;
        let name = parse_back_quoted_name(part.as_bytes(), &mut pos)?;
        (name, part.get(pos..)?)
    } else {
        let (path, rest) = part.split_once(' ')?;
        if path.is_empty() {
            return None;
        }
        (path.to_string(), rest)
    };
    let rest = rest.trim_matches(' ');
    (!rest.is_empty()).then_some((path, rest))
}

/// Parse a bare or backtick-quoted `JSON` path token that carries no trailing
/// type (a `SKIP <path>` entry). A bare token may be a dotted path but must not
/// contain a space; a backtick-quoted token must be the whole remainder.
fn parse_json_path_token(token: &str) -> Option<String> {
    let bytes = token.as_bytes();
    if bytes.first() == Some(&b'`') {
        let mut pos = 1usize;
        let name = parse_back_quoted_name(bytes, &mut pos)?;
        token
            .get(pos..)?
            .trim_matches(' ')
            .is_empty()
            .then_some(name)
    } else if token.is_empty() || token.contains(' ') {
        None
    } else {
        Some(token.to_string())
    }
}

/// Parse a single-quoted string literal (a `SKIP REGEXP '<regex>'` value),
/// applying the server's `writeQuotedString` unescape set via
/// [`parse_enum_name`]. The closing quote must be the end of the token.
fn parse_single_quoted_literal(token: &str) -> Option<String> {
    let bytes = token.as_bytes();
    if bytes.first() != Some(&b'\'') {
        return None;
    }
    let mut pos = 1usize;
    let value = parse_enum_name(bytes, &mut pos)?;
    token
        .get(pos..)?
        .trim_matches(' ')
        .is_empty()
        .then_some(value)
}

/// Whether `func` is a valid `SimpleAggregateFunction` function-name spelling:
/// an ASCII identifier (`[A-Za-z_][A-Za-z0-9_]*`) optionally followed by a
/// balanced parenthesized parameter list running to the end of the token
/// (e.g. `sum`, `anyLast`, `groupArrayLastArray(5)`).
///
/// The parameter contents are NOT semantically validated (the server renders
/// them via `FieldVisitorToString`, mostly numbers, and this crate does not
/// re-derive that grammar); only identifier shape and paren balance are checked
/// so a malformed header surfaces as `UnsupportedType` rather than a wrong
/// decode. The whitelist of allowed function names is deliberately not enforced.
///
/// Shared with `native::encode`, which runs the same check on a
/// caller-constructed `SimpleAggregateFunction` before rendering its header, so
/// a malformed `func` cannot inject extra type-string tokens on the encode side.
pub(crate) fn is_simple_aggregate_func_spelling(func: &str) -> bool {
    let bytes = func.as_bytes();
    // Identifier prefix.
    match bytes.first() {
        Some(b) if b.is_ascii_alphabetic() || *b == b'_' => {}
        _ => return false,
    }
    let mut i = 1usize;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    // Bare identifier: no parameter list.
    if i == bytes.len() {
        return true;
    }
    // Otherwise the remainder must be a balanced `(...)` running to the end. The
    // index math is in-bounds: `i < bytes.len()` here (the bare-identifier return
    // above handled `i == bytes.len()`), so `bytes.len() - 1` is a valid index.
    if bytes[i] != b'(' || bytes[bytes.len() - 1] != b')' {
        return false;
    }
    // `depth` counts open parens with an unsigned counter. It cannot overflow: at
    // most one increment happens per byte, so it stays bounded by the token
    // length, a valid `usize`. Decrementing only after a nonzero check makes the
    // walk obviously total, so a stray closing paren returns false rather than
    // wrapping below zero.
    let mut depth = 0usize;
    for &b in &bytes[i..] {
        match b {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    depth == 0
}

/// Derive a `Decimal`'s on-wire byte width (as a bit count) from its precision.
///
/// ClickHouse backs a `Decimal(P, S)` with a fixed-width signed integer chosen
/// by P (server `DataTypesDecimal` / `createDecimal`, confirmed at
/// v26.6.1.1193-stable):
///
/// - P in  1..=9  -> Int32  (32 bits, 4 bytes/row)
/// - P in 10..=18 -> Int64  (64 bits, 8 bytes/row)
/// - P in 19..=38 -> Int128 (128 bits, 16 bytes/row)
/// - P in 39..=76 -> Int256 (256 bits, 32 bytes/row)
///
/// P must be in 1..=76; a precision of 0 or above 76 has no backing integer and
/// returns `None` (the caller maps it to `UnsupportedType`).
pub(crate) fn decimal_bits_from_precision(precision: u8) -> Option<u16> {
    match precision {
        1..=9 => Some(32),
        10..=18 => Some(64),
        19..=38 => Some(128),
        39..=76 => Some(256),
        _ => None,
    }
}

/// Strip a single pair of surrounding single quotes from a timezone string.
///
/// ClickHouse emits timezones inside single quotes, for example
/// `DateTime('UTC')`. A well-formed server string always has both quotes; if
/// either is missing the input is returned unchanged rather than guessed at.
fn strip_quotes(s: &str) -> &str {
    s.strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .unwrap_or(s)
}

/// Parse the inner `'name' = value, ...` list of an `Enum8`/`Enum16` type
/// string into `(name, value)` pairs, preserving the server's emitted order
/// (ascending by value).
///
/// The list cannot be split on `,` or `=`: a quoted name passes those bytes
/// through unescaped (server `writeQuotedString`, confirmed at
/// v26.6.1.1193-stable). So this walks the string byte by byte: skip spaces,
/// require `'`, read the name until the closing unescaped `'` unescaping the
/// server's set (`\\`, `\'`, `\b`, `\f`, `\n`, `\r`, `\t`, `\0`), skip spaces,
/// require `=`, parse a signed integer that must fit `T` (`i8` for `Enum8`,
/// `i16` for `Enum16`), then skip spaces and require `,` or end of input.
///
/// Returns `None` (-> UnsupportedType) on any malformed escape, out-of-range
/// value, or syntax error. The type string is untrusted wire input, so this
/// never panics. An empty list (`Enum8()`) returns an empty `Vec`; the server
/// does not emit it, but it is harmless and not a decode error. Duplicate names or
/// values are accepted as written rather than rejected: the variants are metadata
/// carried on the `ChType` only (the wire payload is the raw underlying int), so a
/// duplicate cannot corrupt a decoded column, and a server that emits one is
/// preserved for faithful round-tripping through `Display`.
fn parse_enum_variants<T: TryFrom<i64>>(inner: &str) -> Option<Vec<(String, T)>> {
    let bytes = inner.as_bytes();
    let mut pos = 0usize;
    let mut variants: Vec<(String, T)> = Vec::new();

    skip_ascii_spaces(bytes, &mut pos);
    if pos >= bytes.len() {
        // Empty inner list: `Enum8()`. No variants.
        return Some(variants);
    }

    loop {
        skip_ascii_spaces(bytes, &mut pos);

        // Name: a single-quoted, escaped string.
        if bytes.get(pos) != Some(&b'\'') {
            return None;
        }
        pos += 1;
        let name = parse_enum_name(bytes, &mut pos)?;

        // ` = ` separator (spaces optional, the server writes exactly one each
        // side; accept any run of spaces to stay lenient on the untrusted input).
        skip_ascii_spaces(bytes, &mut pos);
        if bytes.get(pos) != Some(&b'=') {
            return None;
        }
        pos += 1;
        skip_ascii_spaces(bytes, &mut pos);

        // Signed integer value. Parse in i64 first, then narrow to T so an
        // out-of-range value for the concrete enum width is rejected.
        let value = parse_enum_value(bytes, &mut pos)?;
        let value = T::try_from(value).ok()?;
        variants.push((name, value));

        // Separator or end of input.
        skip_ascii_spaces(bytes, &mut pos);
        match bytes.get(pos) {
            None => return Some(variants),
            Some(&b',') => pos += 1,
            Some(_) => return None,
        }
    }
}

/// Advance `pos` past any run of ASCII space (0x20) bytes.
fn skip_ascii_spaces(bytes: &[u8], pos: &mut usize) {
    while bytes.get(*pos) == Some(&b' ') {
        *pos += 1;
    }
}

/// Read an enum variant name from `bytes` starting just after the opening `'`,
/// advancing `pos` past the closing `'`. Applies the server's unescape set; any
/// unknown escape or a missing closing quote returns `None`.
fn parse_enum_name(bytes: &[u8], pos: &mut usize) -> Option<String> {
    let mut name = Vec::new();
    loop {
        let b = *bytes.get(*pos)?;
        *pos += 1;
        match b {
            b'\'' => {
                // Closing quote. The name bytes are UTF-8 (the whole type string
                // came from a `String` validated as UTF-8 in the header), so
                // this conversion succeeds for any well-formed input.
                return String::from_utf8(name).ok();
            }
            b'\\' => {
                let esc = *bytes.get(*pos)?;
                *pos += 1;
                let decoded = match esc {
                    b'\\' => b'\\',
                    b'\'' => b'\'',
                    b'b' => 0x08,
                    b'f' => 0x0C,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'0' => 0x00,
                    _ => return None, // unknown escape
                };
                name.push(decoded);
            }
            other => name.push(other),
        }
    }
}

/// Parse a signed decimal integer (optional leading `-`) from `bytes`,
/// advancing `pos` past the digits. Returns `None` on no digits or overflow.
fn parse_enum_value(bytes: &[u8], pos: &mut usize) -> Option<i64> {
    let start = *pos;
    if bytes.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    let digits_start = *pos;
    while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
        *pos += 1;
    }
    if *pos == digits_start {
        return None; // no digits
    }
    // The slice is `[-]?[0-9]+`, all ASCII, so it is valid UTF-8 and parses as
    // i64 unless it overflows, which `parse` reports as an error.
    std::str::from_utf8(&bytes[start..*pos]).ok()?.parse().ok()
}

/// Parse the inner element list of a `Tuple(...)` type string into
/// `(optional name, element type)` pairs, preserving declaration order.
///
/// An empty (or all-spaces) list is `Tuple()`. Otherwise the list is split on
/// top-level commas ([`split_top_level_commas`]) and each element is parsed by
/// [`parse_tuple_element`] at `depth + 1`. Any malformed element (unterminated
/// quoting, a name without a type, an unknown element type) returns `None`
/// (-> `UnsupportedType`); the type string is untrusted wire input, so this
/// never panics. Name validation is separate from parsing. ClickHouse 26.3
/// allows the exact name `null`, which newer servers and the codec reject.
fn parse_tuple_elements(
    inner: &str,
    depth: usize,
    mode: TypeParseMode<'_>,
) -> Option<Vec<(Option<String>, ChType)>> {
    let trimmed = inner.trim_matches(' ');
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    let parts = split_top_level_commas(trimmed)?;
    let mut elements = Vec::with_capacity(parts.len());
    for part in parts {
        elements.push(parse_tuple_element(part.trim_matches(' '), depth, mode)?);
    }
    Some(elements)
}

/// Split a tuple element list on the commas at nesting depth 0, skipping over
/// parenthesized groups, single-quoted strings (an Enum element's variant
/// names, a DateTime timezone), and backtick-quoted element names. Inside
/// either quote form a backslash consumes the next byte (the server's lexer
/// never lets `\` close a quote), and inside backticks a doubled backtick is
/// the escaped-backtick form, not a close-then-reopen. Returns `None` on
/// unbalanced parentheses or an unterminated quote, which only a malformed
/// header can produce.
fn split_top_level_commas(s: &str) -> Option<Vec<&str>> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.checked_sub(1)?;
                i += 1;
            }
            b',' if depth == 0 => {
                parts.push(&s[start..i]);
                i += 1;
                start = i;
            }
            quote @ (b'\'' | b'`') => {
                i += 1;
                loop {
                    let b = *bytes.get(i)?; // unterminated quote -> malformed
                    i += 1;
                    if b == b'\\' {
                        // A backslash escape consumes the next byte, so an
                        // escaped quote cannot close the string. A trailing
                        // lone backslash is unterminated input.
                        if i >= bytes.len() {
                            return None;
                        }
                        i += 1;
                    } else if b == quote {
                        if quote == b'`' && bytes.get(i) == Some(&b'`') {
                            i += 1; // doubled backtick: escaped, stay inside
                        } else {
                            break;
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    // All split points are ASCII delimiters, so every slice boundary is a char
    // boundary.
    parts.push(&s[start..]);
    Some(parts)
}

/// Parse one tuple element, `part` already trimmed: either a bare type
/// (`Int32`), a bare-identifier name then the type (`a Int32`), or a
/// backtick-quoted name then the type (`` `a b` Int32 ``).
///
/// Supported type names have no spaces outside parentheses or quotes. An
/// ASCII identifier before the first space is a field name, including keywords
/// that older servers print without backticks.
fn parse_tuple_element(
    part: &str,
    depth: usize,
    mode: TypeParseMode<'_>,
) -> Option<(Option<String>, ChType)> {
    let bytes = part.as_bytes();
    if bytes.first() == Some(&b'`') {
        let mut pos = 1usize;
        let name = parse_back_quoted_name(bytes, &mut pos)?;
        // `pos` sits just past the closing backtick, an ASCII boundary. The
        // rest, after the separating spaces, must be a parseable element type.
        let rest = part[pos..].trim_matches(' ');
        if rest.is_empty() {
            return None; // a name with no type
        }
        let ch_type = parse_ch_type_depth(rest, depth + 1, mode)?;
        return Some((Some(name), ch_type));
    }
    if let Some((first, rest)) = part.split_once(' ') {
        if crate::schema::is_ascii_identifier(first) {
            let rest = rest.trim_matches(' ');
            if rest.is_empty() {
                return None; // a name with no type
            }
            let ch_type = parse_ch_type_depth(rest, depth + 1, mode)?;
            if let TypeParseMode::Logical(Some(legacy_keyword)) = mode {
                if !crate::schema::is_bare_identifier(first) {
                    legacy_keyword.set(true);
                }
            }
            return Some((Some(first.to_string()), ch_type));
        }
    }
    let ch_type = parse_ch_type_depth(part, depth + 1, mode)?;
    Some((None, ch_type))
}

/// Read a backtick-quoted tuple element name from `bytes` starting just after
/// the opening backtick, advancing `pos` past the closing backtick.
///
/// The server WRITES only `writeBackQuotedString`'s escapes (`\``, `\\`, and
/// the C0 letter escapes; see `escape_back_quoted` in `crate::schema`), but its
/// own READERS are more permissive, and this parser mirrors the reader side
/// (confirmed at v26.6.1.1193-stable: `Lexer.cpp` `quotedString<'`'>`,
/// `ReadHelpers.cpp` `readBackQuotedStringWithSQLStyle`, `ReadHelpers.h`
/// `parseEscapeSequence`): a doubled backtick is one literal backtick, and a
/// backslash escape accepts `\xAA` (the hex byte), `\N` (empty, nothing
/// appended), the control escapes `\a \b \e \f \n \r \t \v \0`, and ANY other
/// `\c` as the literal `c` with the backslash dropped. A lone backslash always
/// consumes the following byte, so an escaped backtick never closes the name.
/// Unterminated or truncated input returns `None` (-> `UnsupportedType`),
/// never a panic. The decoded bytes must be valid UTF-8 (a `\xAA` escape can
/// break that), or the name is rejected.
fn parse_back_quoted_name(bytes: &[u8], pos: &mut usize) -> Option<String> {
    let mut name = Vec::new();
    loop {
        let b = *bytes.get(*pos)?;
        *pos += 1;
        match b {
            b'`' => {
                if bytes.get(*pos) == Some(&b'`') {
                    // Doubled backtick: the SQL-style escaped form.
                    *pos += 1;
                    name.push(b'`');
                } else {
                    return String::from_utf8(name).ok();
                }
            }
            b'\\' => {
                let esc = *bytes.get(*pos)?;
                *pos += 1;
                match esc {
                    b'x' => {
                        // \xAA: exactly two hex digits for one raw byte.
                        let hi = hex_digit(*bytes.get(*pos)?)?;
                        let lo = hex_digit(*bytes.get(*pos + 1)?)?;
                        *pos += 2;
                        name.push((hi << 4) | lo);
                    }
                    b'N' => {} // \N is the empty escape; nothing appended
                    b'a' => name.push(0x07),
                    b'b' => name.push(0x08),
                    b'e' => name.push(0x1B),
                    b'f' => name.push(0x0C),
                    b'n' => name.push(b'\n'),
                    b'r' => name.push(b'\r'),
                    b't' => name.push(b'\t'),
                    b'v' => name.push(0x0B),
                    b'0' => name.push(0x00),
                    // Any other escaped byte (including ` and \) is itself.
                    other => name.push(other),
                }
            }
            other => name.push(other),
        }
    }
}

/// The value of one ASCII hex digit, or `None` for a non-hex byte.
fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Whether `dict_value_type` (the removeNullable inner of a `LowCardinality`) is
/// an inner type this crate decodes and ClickHouse permits inside
/// `LowCardinality`.
///
/// ClickHouse gates LowCardinality inners on
/// `IDataType::canBeInsideLowCardinality()`, checked in the
/// `DataTypeLowCardinality` constructor after `removeNullable` (confirmed at
/// v26.6.1.1193-stable). That predicate is true for `String`, `FixedString`, the
/// fixed-width numerics, and the number-backed temporals `Date`/`Date32`/
/// `DateTime`/`Time`, and every `Interval*` (`Bool` is a `UInt8`-backed number
/// and also qualifies). It is
/// false for `DateTime64`, `Time64`, and every `Decimal`, which are
/// `DataTypeDecimalBase` subclasses, so those are rejected here even though the
/// crate decodes them as ordinary columns. `UUID`/`IPv4`/`IPv6` are permitted by
/// the server and decoded by this crate, so they are in the allowlist: the
/// dictionary body is the inner type's plain bulk form (4 raw bytes per entry for
/// `IPv4`, 16 raw bytes per entry for `UUID`/`IPv6`), decoded through the shared
/// per-type body decoder.
///
/// The fixed-width numeric, temporal, and Interval inners require the server's
/// `allow_suspicious_low_cardinality_types=1` for persisted schema declarations
/// and explicit `CAST` targets. That is a server-side type-use guard only and
/// has no effect on the wire bytes or on decoding a column the server already
/// produced. `UUID` (like `String` and `FixedString`) is allowed
/// unconditionally; `IPv4`/`IPv6` need the suspicious setting at those same
/// boundaries, again with no wire effect.
pub(crate) fn is_low_cardinality_inner(dict_value_type: &ChType) -> bool {
    // A name-decoration alias is legal inside `LowCardinality` exactly when the
    // physical type it delegates to is, so `is_low_cardinality_inner(SAF(T))` ==
    // `is_low_cardinality_inner(T)`. Confirmed live at v26.6.1.1193-stable:
    // `LowCardinality(SimpleAggregateFunction(anyLast, String))` is a legal
    // header. A geo/`Nested` alias resolves to a `Tuple`/`Array`, which is not in
    // the allowlist, so those stay rejected.
    if let Some(under) = dict_value_type.physical_delegate_ref() {
        return is_low_cardinality_inner(under.as_ref());
    }
    matches!(
        dict_value_type,
        ChType::Bool
            | ChType::Int8
            | ChType::Int16
            | ChType::Int32
            | ChType::Int64
            | ChType::UInt8
            | ChType::UInt16
            | ChType::UInt32
            | ChType::UInt64
            | ChType::Float32
            | ChType::Float64
            | ChType::BFloat16
            // The wide integers are `DataTypeNumberBase` subclasses whose
            // `canBeInsideLowCardinality()` is final-true, so
            // `LowCardinality(Int128)` etc. are legal on the wire (the server
            // ships tests `02125_low_cardinality_int256` and
            // `02459_low_cardinality_uint128_aggregator`). Unlike `Decimal`/
            // `Enum` (forbidden inners), they belong in this allowlist. Their
            // dictionary body is the plain fixed-width run (16/32 bytes per
            // entry), decoded through the shared per-type body decoder. The
            // `allow_suspicious_low_cardinality_types` setting gates CREATE only,
            // not the wire.
            | ChType::Int128
            | ChType::UInt128
            | ChType::Int256
            | ChType::UInt256
            | ChType::String
            | ChType::FixedString(_)
            | ChType::Date
            | ChType::Date32
            | ChType::DateTime { .. }
            | ChType::Time
            | ChType::Interval(_)
            | ChType::Uuid
            | ChType::Ipv4
            | ChType::Ipv6
    )
}

/// Resolve a `LowCardinality` inner type to `(nullable, dict_value_type)`, the
/// single source of truth every `LowCardinality` site consults so they cannot
/// disagree on nullability or the dictionary value type.
///
/// `inner` is the type spelled inside `LowCardinality(...)`. On the wire it may
/// be wrapped in any number of `SimpleAggregateFunction` name decorations
/// (the only alias legal inside `LowCardinality`) around at most one `Nullable`,
/// with further `SimpleAggregateFunction` decorations under that `Nullable`.
/// ClickHouse always nests `Nullable` inside `LowCardinality`, never the reverse,
/// so at most one `Nullable` is reachable. This strips the full outer SAF chain,
/// unwraps an optional `Nullable`, then strips any further SAF chain beneath it,
/// returning whether the dictionary is nullable together with the physical value
/// type its per-block dictionary body is serialized as.
///
/// Confirmed live at v26.6.1.1193-stable:
/// `LowCardinality(SimpleAggregateFunction(anyLast, Nullable(String)))` is a real
/// server header (hexdump-verified), and a chained SAF such as
/// `SimpleAggregateFunction(anyLast, SimpleAggregateFunction(sum, UInt64))` is
/// constructible, so a single-level see-through is not enough. `SimpleAggregateFunction`
/// is a pure name decoration whose inner is a `Box<ChType>` we can borrow, so this
/// returns a borrow rather than an owned type; the geo/`Nested` aliases are never
/// legal here and resolve (through `is_low_cardinality_inner`) to a rejected
/// `Tuple`/`Array` anyway.
///
/// Public so a binding crate resolves a `LowCardinality` inner the same way,
/// rather than duplicating the SAF/`Nullable` stripping and drifting from it.
pub fn low_cardinality_dict_value_type(inner: &ChType) -> (bool, &ChType) {
    fn strip_saf(mut t: &ChType) -> &ChType {
        while let ChType::SimpleAggregateFunction { inner, .. } = t {
            t = inner.as_ref();
        }
        t
    }
    match strip_saf(inner) {
        ChType::Nullable(t) => (true, strip_saf(t.as_ref())),
        other => (false, other),
    }
}

/// Whether `key` is a legal `Map(K, V)` key type, the server's
/// `DataTypeMap::isValidKeyType` (`!isNullableOrLowCardinalityNullable`,
/// confirmed at v26.6.1.1193-stable): `Nullable(K)` and
/// `LowCardinality(Nullable(K))` keys are forbidden; a plain
/// `LowCardinality(K)` key is legal. `pub(crate)` so the encoder's validation
/// enforces the same constraint on caller-constructed types.
///
/// A name-decoration alias key resolves through [`ChType::physical_delegate`],
/// so a `SimpleAggregateFunction(sum, UInt64)` key is legal (it delegates to a
/// plain `UInt64`) while a `SimpleAggregateFunction(anyLast, Nullable(String))`
/// key is not (it delegates to `Nullable(String)`).
pub(crate) fn is_valid_map_key_type(key: &ChType) -> bool {
    if let Some(under) = key.physical_delegate_ref() {
        return is_valid_map_key_type(under.as_ref());
    }
    match key {
        ChType::Nullable(_) => false,
        ChType::LowCardinality(inner) => !matches!(inner.as_ref(), ChType::Nullable(_)),
        _ => true,
    }
}

#[cfg(test)]
mod tuple_field_name_tests {
    use super::*;

    #[test]
    fn legacy_variant_declarations_check_keyword_order() {
        for (bare, quoted) in [
            (
                "Variant(\n    Tuple(a UInt8),\n    Tuple(values UInt8)\n)",
                "Variant(Tuple(a UInt8), Tuple(`values` UInt8))",
            ),
            (
                "Variant(Array(Nested(VaLuEs UInt8)), Array(Nested(X UInt8)))",
                "Variant(Array(Nested(`VaLuEs` UInt8)), Array(Nested(X UInt8)))",
            ),
            (
                "Variant(Array(Tuple(a UInt8)), Array(Tuple(from UInt8)))",
                "Variant(Array(Tuple(a UInt8)), Array(Tuple(`from` UInt8)))",
            ),
            (
                "Variant(Array(Variant(Tuple(a UInt8))), Array(Variant(Tuple(from UInt8))))",
                "Variant(Array(Variant(Tuple(a UInt8))), Array(Variant(Tuple(`from` UInt8))))",
            ),
            (
                "Variant(Tuple(a String), Tuple(select UInt8))",
                "Variant(Tuple(a String), Tuple(`select` UInt8))",
            ),
        ] {
            assert_eq!(parse_ch_type(bare), None, "{bare}");
            assert!(parse_ch_type(quoted).is_some(), "{quoted}");
        }

        assert_eq!(
            parse_ch_type("Variant(UInt8, Tuple(values UInt8))"),
            Some(ChType::Variant(vec![
                ChType::Tuple(vec![(Some("values".into()), ChType::UInt8)]),
                ChType::UInt8,
            ])),
        );
    }

    #[test]
    fn legacy_variant_order_uses_one_quoting_rule_for_all_alternatives() {
        for (keyword, other, accepted) in [("values", "z", true), ("VaLuEs", "X", false)] {
            for kind in ["Tuple", "Nested"] {
                let first = format!("{kind}(`from` UInt8, {keyword} UInt8)");
                let second = format!("{kind}(`from` UInt8, {other} UInt8, k UInt64)");
                for members in [
                    format!("{first}, {second}"),
                    format!("Array({first}), Array({second})"),
                    format!("Array(Variant({first})), Array(Variant({second}))"),
                    format!(
                        "{kind}(`from` Enum8('z'=2,'a'=1), {keyword} UInt8), \
                         {kind}(`from` Enum8('a'=1,'z'=2), {other} UInt8, k UInt64)"
                    ),
                ] {
                    let input = format!("Variant({members})");
                    assert_eq!(parse_ch_type(&input).is_some(), accepted, "{input}");
                }
            }
        }
    }

    #[test]
    fn legacy_variant_order_handles_deeply_nested_variants() {
        let mut input = "Variant(Tuple(values Enum8('z'=2,'a'=1)))".to_string();
        for _ in 0..30 {
            input = format!("Variant(Array({input}))");
        }
        assert!(parse_ch_type(&input).is_some());
    }

    #[test]
    fn legacy_variant_order_accepts_exact_depth_limit() {
        for (arrays, accepted) in [(MAX_TYPE_DEPTH - 2, true), (MAX_TYPE_DEPTH - 1, false)] {
            let input = format!(
                "Variant(Tuple(values {}Enum8('z'=2,'a'=1){}))",
                "Array(".repeat(arrays),
                ")".repeat(arrays),
            );
            assert_eq!(parse_ch_type(&input).is_some(), accepted, "{arrays} arrays");
        }
    }

    #[test]
    fn legacy_variant_order_preserves_json_path_quoting() {
        assert_eq!(
            parse_ch_type("Variant(JSON(a Tuple(values UInt8)), JSON(from UInt8))"),
            None,
        );
        assert_eq!(
            parse_ch_type("Variant(JSON(a Tuple(values Enum16('z'=2,'a'=1))), JSON(from UInt8))"),
            None,
        );
    }

    #[test]
    fn legacy_variant_order_quotes_dotted_json_paths_and_typed_skip() {
        for (quoted, bare) in [
            ("`a.b` UInt8", "a.b UInt8"),
            ("SKIP `a.b`", "SKIP a.b"),
            ("`sKiP` UInt8", "sKiP UInt8"),
        ] {
            for (field, accepted) in [("a", false), ("Z", true)] {
                let input = format!(
                    "Variant(Tuple(j JSON(max_dynamic_types=32, {quoted}), values Enum8('z'=2,'a'=1)), \
                     Tuple(j JSON({bare}), {field} UInt8, k UInt64))"
                );
                assert_eq!(parse_ch_type(&input).is_some(), accepted, "{input}");
            }
        }
    }

    #[test]
    fn legacy_variant_order_normalizes_json_arguments() {
        let input = "JSON(SKIP REGEXP 'z', SKIP `from`, max_dynamic_paths=13, \
                     values Tuple(`from` UInt8,values Enum8('z'=2,'a'=1)), SKIP from, \
                     `skip` UInt8, SKIP `a.b`, SKIP REGEXP 'a\\'b', max_dynamic_types=7)";
        let expected = "JSON(max_dynamic_types=7, max_dynamic_paths=13, `skip` UInt8, \
                        values Tuple(`from` UInt8, values Enum8('a' = 1, 'z' = 2)), \
                        SKIP `a.b`, SKIP from, SKIP REGEXP 'a\\'b', SKIP REGEXP 'z')";
        assert_eq!(
            format_input_quoted_name(input, 0).as_deref(),
            Some(expected)
        );
        assert_eq!(
            format_input_quoted_name("JSON(max_dynamic_paths=1024, max_dynamic_types=32)", 0)
                .as_deref(),
            Some("JSON"),
        );
    }

    #[test]
    fn legacy_variant_order_rejects_mixed_quoting_in_duplicates() {
        assert_eq!(
            parse_ch_type(
                "Variant(Tuple(from UInt8, values String), Tuple(from UInt8, `values` String))"
            ),
            None,
        );
        assert_eq!(
            parse_ch_type(
                "Variant(Tuple(from Enum8('z'=2,'a'=1), values String), \
                 Tuple(from Enum8('a'=1,'z'=2), `values` String))",
            ),
            None,
        );
    }

    #[test]
    fn legacy_variant_order_preserves_quoted_fields_alongside_bare_null() {
        assert!(
            parse_ch_type("Variant(Tuple(`values` UInt8, NULL UInt8), Tuple(a String))").is_some()
        );
        assert!(parse_ch_type(
            "Variant(Tuple(`values` Enum16('z'=2,'a'=1), NULL UInt8), Tuple(a String))",
        )
        .is_some());
    }

    #[test]
    fn legacy_variant_order_normalizes_nested_variant_members() {
        assert_eq!(
            parse_ch_type(
                "Variant(Tuple(x Variant(Enum8('z' = 2, 'a' = 1), UInt64), values UInt8), \
                 Tuple(x Variant(UInt64, Enum8('a' = 1, 'z' = 2)), a UInt8, k UInt64))",
            ),
            None,
        );
    }

    #[test]
    fn legacy_variant_order_drops_decorated_nothing_in_nested_variant() {
        assert_eq!(
            parse_ch_type(
                "Variant(Tuple(x Variant(SimpleAggregateFunction(anyLast, Nothing), \
                 Enum8('z'=2,'a'=1), UInt64), values UInt8), \
                 Tuple(x Variant(UInt64, Enum8('a'=1,'z'=2)), a UInt8, k UInt64))",
            ),
            None,
        );
    }

    #[test]
    fn legacy_variant_order_deduplicates_enums_after_aggregate_arguments() {
        let ty = parse_ch_type(
            "Variant(Tuple(x AggregateFunction(count, Variant(String, UInt64)), \
             values Enum8('z' = 2, 'a' = 1)), \
             Tuple(x AggregateFunction(count, Variant(String, UInt64)), \
             values Enum8('a' = 1, 'z' = 2)), UInt64)",
        );
        assert!(matches!(ty, Some(ChType::Variant(alts)) if alts.len() == 2));
    }

    #[test]
    fn legacy_variant_order_normalizes_tuple_spacing() {
        assert!(parse_ch_type(
            "Variant(Tuple(values Enum8('x' = 1),a UInt8), \
             Tuple(values Enum8('x'=1), b UInt8, k UInt64))",
        )
        .is_some());
        assert_eq!(
            parse_ch_type(
                "Variant(Tuple(x Enum8('z'=2,'a'=1), values UInt8), \
                 Tuple(x Enum8('a'=1,'z'=2),a UInt8))",
            ),
            None,
        );
    }

    #[test]
    fn legacy_variant_order_keeps_function_parameters_opaque() {
        let function = "SimpleAggregateFunction(customEnum8('z' = 2, 'a' = 1), UInt64)";
        assert_eq!(
            format_input_quoted_name(function, 0).as_deref(),
            Some(function)
        );
        let ty = parse_ch_type(&format!("Variant(Tuple(values UInt8), {function})")).unwrap();
        assert_eq!(
            ty.to_string(),
            format!("Variant({function}, Tuple(`values` UInt8))")
        );
    }

    #[test]
    fn legacy_variant_order_uses_sorted_enums_with_original_quoting() {
        let unsorted = "Enum8('z' = 2, 'a' = 1)";
        let sorted = "Enum8('a' = 1, 'z' = 2)";
        let other = "Enum8('m' = 1, 'n' = 2)";
        for (declaration, expected) in [
            (
                "Tuple(values Enum8('z'=2,'a'=1)), Tuple(values Enum8('a'=1,'z'=2))".into(),
                format!("Tuple(`values` {sorted})"),
            ),
            (
                format!("Tuple(values UInt8), {unsorted}, {other}"),
                format!("{unsorted}, {other}, Tuple(`values` UInt8)"),
            ),
            (
                format!("Tuple(values UInt8), {sorted}, {unsorted}"),
                format!("{unsorted}, Tuple(`values` UInt8)"),
            ),
            (
                format!("Tuple(values {unsorted}), Tuple(values {sorted})"),
                format!("Tuple(`values` {sorted})"),
            ),
            (
                format!(
                    "Array(Variant(Enum16('z'=2,'a'=1), Tuple(values {unsorted}))), \
                     Array(Variant(Enum16('a'=1,'z'=2), Tuple(values {sorted})))"
                ),
                format!("Array(Variant(Enum16('a' = 1, 'z' = 2), Tuple(`values` {sorted})))"),
            ),
            (
                format!("Tuple(values {unsorted}), Tuple(values {other})"),
                format!("Tuple(`values` {unsorted}), Tuple(`values` {other})"),
            ),
            (
                "Tuple(values Enum8('z)' = 2, 'a' = -1)), Tuple(values Enum8('a' = -1, 'z)' = 2))"
                    .into(),
                "Tuple(`values` Enum8('a' = -1, 'z)' = 2))".into(),
            ),
            (
                r"Tuple(values Enum8('z\')' = 2, 'a' = 1)), Tuple(values Enum8('a' = 1, 'z\')' = 2))".into(),
                r"Tuple(`values` Enum8('a' = 1, 'z\')' = 2))".into(),
            ),
        ] {
            let input = format!("Variant({declaration})");
            assert_eq!(
                parse_ch_type(&input).unwrap().to_string(),
                format!("Variant({expected})")
            );
        }
        for declaration in [
            "Tuple(x Enum8('z'=2,'a'=1), values UInt8), Tuple(x Enum8('a'=1,'z'=2), a UInt8)"
                .into(),
            format!("Tuple(values {unsorted}), Tuple(a UInt8)"),
            format!("Tuple(values {unsorted}), Tuple(`values` {sorted})"),
            "Tuple(values UInt8), Tuple(`values` UInt8)".into(),
        ] {
            assert_eq!(parse_ch_type(&format!("Variant({declaration})")), None);
        }
    }

    #[test]
    fn legacy_variant_duplicates_check_every_spelling() {
        assert_eq!(
            parse_ch_type("Variant(Tuple(a UInt8), Tuple(values UInt8), Tuple(`values` UInt8))"),
            None,
        );
        assert_eq!(
            parse_ch_type("Variant(Tuple(values UInt8), Tuple(values UInt8), UInt8)"),
            Some(ChType::Variant(vec![
                ChType::Tuple(vec![(Some("values".into()), ChType::UInt8)]),
                ChType::UInt8,
            ])),
        );
    }

    #[test]
    fn keyword_and_type_names_parse_as_tuple_fields() {
        let mut failures = Vec::new();
        for name in [
            "values", "Values", "from", "null", "NULL", "Null", "FROM", "distinct", "all", "table",
            "select", "where", "order", "group", "limit", "as", "not", "and", "in", "array",
            "tuple", "nullable", "map", "UInt8", "String", "Nullable",
        ] {
            let expected = ChType::Tuple(vec![(Some(name.into()), ChType::UInt8)]);
            let bare = format!("Tuple({name} UInt8)");
            let quoted = format!("Tuple(`{name}` UInt8)");
            for input in [bare, quoted, expected.to_string()] {
                if parse_ch_type(&input).as_ref() != Some(&expected) {
                    failures.push(input);
                }
            }
        }
        assert!(failures.is_empty(), "failed to parse {failures:?}");
    }

    #[test]
    fn bare_tuple_field_names_parse_in_nested_types() {
        let mut failures = Vec::new();
        for input in [
            "Array(Tuple(values UInt8))",
            "Map(String, Tuple(values UInt8))",
            "Nullable(Tuple(values UInt8))",
            "Tuple(values LowCardinality(String))",
            "Tuple(outer Tuple(values UInt8))",
            "Tuple(values String, b UInt8)",
            "Nested(values UInt8)",
        ] {
            let quoted = input.replace("values", "`values`");
            let expected = parse_ch_type(&quoted).expect("quoted field");
            match parse_ch_type(input) {
                Some(parsed) if parsed == expected => {
                    assert_eq!(parse_ch_type(&parsed.to_string()), Some(parsed), "{input}");
                }
                _ => failures.push(input),
            }
        }
        assert!(failures.is_empty(), "failed to parse {failures:?}");
    }

    #[test]
    fn malformed_bare_tuple_fields_still_fail() {
        for input in [
            "Tuple(values)",
            "Tuple(1abc UInt8)",
            "Tuple(`values UInt8)",
            "Tuple(values )",
        ] {
            assert_eq!(parse_ch_type(input), None, "{input}");
        }
    }
}

#[cfg(test)]
mod json_type_tests {
    use super::*;

    #[test]
    fn json_type_names_roundtrip() {
        for (declaration, canonical) in [
            ("JSON(SKIP `skip`)", "JSON(SKIP skip)"),
            ("JSON(SKIP `Skip`)", "JSON(SKIP Skip)"),
            ("JSON(SKIP `SKIP`)", "JSON(SKIP SKIP)"),
            ("JSON(`skip` UInt8)", "JSON(`skip` UInt8)"),
            ("JSON(`Skip` UInt8)", "JSON(`Skip` UInt8)"),
            ("JSON(`SKIP` UInt8)", "JSON(`SKIP` UInt8)"),
            (
                "JSON(`REGEXP` UInt8, SKIP `regexp`)",
                "JSON(REGEXP UInt8, SKIP regexp)",
            ),
            ("JSON(SKIP `REGEXP`)", "JSON(SKIP REGEXP)"),
            (
                "JSON(`null` UInt8, SKIP `NULL`)",
                "JSON(`null` UInt8, SKIP `NULL`)",
            ),
            (
                "JSON(`from` UInt8, SKIP `values`)",
                "JSON(`from` UInt8, SKIP `values`)",
            ),
            (
                "JSON(`a.b` UInt8, SKIP `c.d`)",
                "JSON(`a.b` UInt8, SKIP `c.d`)",
            ),
            (
                "JSON(a UInt8, max_dynamic_paths=1024, max_dynamic_types=32)",
                "JSON(a UInt8)",
            ),
            (
                "JSON(SKIP REGEXP 'z.*', SKIP `skip`, SKIP a, SKIP a, c String, b0 UInt8, \
                 max_dynamic_paths=8, SKIP REGEXP 'a,\\\\d', max_dynamic_types=3, \
                 SKIP REGEXP 'z.*')",
                "JSON(max_dynamic_types=3, max_dynamic_paths=8, b0 UInt8, c String, SKIP a, \
                 SKIP skip, SKIP REGEXP 'a,\\\\d', SKIP REGEXP 'z.*', SKIP REGEXP 'z.*')",
            ),
        ] {
            for (parse, input) in [
                (parse_ch_type as fn(&str) -> _, declaration),
                (parse_wire_type, canonical),
            ] {
                let ty = parse(input).unwrap_or_else(|| panic!("{input}"));
                let rendered = ty.to_string();
                assert_eq!(rendered, canonical, "{input}");
                assert_eq!(parse(&rendered), Some(ty), "{rendered}");
            }
        }
    }

    #[test]
    fn json_skip_variant_member_order() {
        for (prefix, suffix) in [
            ("", ""),
            ("Tuple(a ", ")"),
            ("Map(String, ", ")"),
            ("Array(", ")"),
            ("Tuple(a Nullable(", "))"),
        ] {
            let first = format!("{prefix}JSON(SKIP a){suffix}");
            let second = format!("{prefix}JSON(SKIP skip){suffix}");
            let canonical = format!("Variant({first}, {second})");
            let declaration = format!("Variant({second}, {first})");
            let expected = ChType::Variant(vec![
                parse_ch_type(&first).unwrap(),
                parse_ch_type(&second).unwrap(),
            ]);
            for parsed in [parse_ch_type(&declaration), parse_wire_type(&canonical)] {
                let ty = parsed.unwrap();
                assert_eq!(ty, expected, "{canonical}");
                assert_eq!(ty.to_string(), canonical);
            }
        }
        let nullable = "Nullable(JSON(SKIP skip))";
        assert_eq!(parse_wire_type(nullable).unwrap().to_string(), nullable);
    }
}

#[cfg(test)]
mod whitespace_tests {
    use super::*;

    #[test]
    fn canonical_names_are_borrowed() {
        for name in [
            "UInt8",
            "Tuple(x Float64, y Float64)",
            "Enum8('a b' = 1, 'c,d' = 2)",
            "AggregateFunction(quantiles(0.5, 0.9), Float64)",
            "JSON(max_dynamic_paths=10, `a.b` UInt32, SKIP REGEXP 'x.*')",
        ] {
            assert!(
                matches!(normalize_type_whitespace(name), Cow::Borrowed(_)),
                "{name}"
            );
        }
    }

    #[test]
    fn rewrites_insignificant_whitespace_only() {
        assert_eq!(
            normalize_type_whitespace("  Array( UInt8 ) "),
            "Array(UInt8)"
        );
        assert_eq!(
            normalize_type_whitespace("Tuple(\n    a UInt8,\n    b String)"),
            "Tuple(a UInt8, b String)"
        );
        assert_eq!(
            normalize_type_whitespace("Enum8( 'x  y' = 1 )"),
            "Enum8('x  y' = 1)"
        );
        assert_eq!(
            normalize_type_whitespace("Enum8('it\\'s  ' = 1 )"),
            "Enum8('it\\'s  ' = 1)"
        );
    }

    #[test]
    fn malformed_input_does_not_panic() {
        for name in [
            "",
            " ",
            "'",
            "`",
            "Enum8('unterminated  ",
            "Enum8('a\\",
            "(((",
            " ) , (",
        ] {
            let _ = normalize_type_whitespace(name);
            let _ = parse_ch_type(name);
        }
        assert_eq!(normalize_type_whitespace(""), "");
        assert_eq!(normalize_type_whitespace("   "), "");
    }
}
