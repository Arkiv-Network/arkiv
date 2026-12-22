# Query language conformance tracker

Where the implementation of the `arkiv_query` language departs from
[api-spec.md §4](api-spec.md#4-read-path--the-arkiv_query-language), and what
is left to do about it.

- **Baseline:** commit `7f81691` (reviewed 2026-10-26).
- **Code in scope:** the parser (`crates/arkiv-query`), the `Query` AST and its
  lowering to a store filter (`crates/arkiv-interfaces`), the GolemDB adapter
  (`crates/arkiv-golemdb`) and the RPC (`crates/arkiv-reth-rpc`).
- **Evidence:** "parser" results were obtained by running the query through
  `arkiv_query::parse`. "code" results come from reading the code path and the
  adapter's own unit tests, not from a live node.
- **Line numbers** are as of the last update to this file; the function names
  next to them are the stable reference.

Status values: `open`, `in progress`, `done`, `decision` (choose between
changing the code and changing the spec).

## Summary

| ID | Item | Layer | Priority | Status |
|---|---|---|---|---|
| [Q1](#q1--not-fails-on-golemdb) | `NOT` fails on GolemDB with an internal error | GolemDB adapter, RPC | P1 | done |
| [Q2](#q2--golemdb-treats-key-and-bytes32-as-one-type) | GolemDB treats `key` and `bytes32` as one type | GolemDB adapter | P1 | open |
| [Q3](#q3--range-operators-only-on-numeric-types) | Range operators only on numeric types | parser, store | P1 | done |
| [Q4](#q4---is-rejected) | `!=` is rejected | parser, AST | P2 | done |
| [Q5](#q5--between-is-not-implemented) | `BETWEEN` is not implemented | lexer, parser, AST, store | P2 | done |
| [Q6](#q6--untagged-quoted-strings-accepted-for-system-attributes) | Untagged quoted strings accepted for `$owner` `$creator` `$key` | parser | P3 | decision |
| [Q7](#q7--type-tags-are-case-insensitive) | Type tags are case-insensitive | lexer, parser | P3 | decision |
| [Q8](#q8--andor-nesting-capped-at-4-levels) | `AND`/`OR` nesting capped at 4 levels | parser limits | P3 | decision |
| [Q9](#q9--attributes-named-like-keywords-or-type-tags-could-not-be-queried) | Attributes named like keywords or type tags could not be queried | lexer, parser, spec | P2 | done |
| [S1–S6](#spec-text-issues) | Problems in the spec text itself | spec | P2 | open |
| [D1–D2](#out-of-date-crate-docs) | Out-of-date crate docs | docs | P3 | in progress |

Suggested order: Q2 first, since it affects every deployment. Q1, Q3, Q4 and
Q5 are done.

---

## Q1 — `NOT` fails on GolemDB

**Status:** done · **Priority:** P1

**Spec:** `NOT (…)` is the full complement, evaluated against the
active-entity set.

**Code:** the parser builds `Query::Not`. GolemDB answers `NOT` natively
(GolemDB #186): the adapter maps `Filter::Not` to `golemdb::Filter::Not`, the
full complement over live records. It used to return
`StoreError::NotImplemented`, which the RPC reported as a generic `-32603`.

**Where:**
- [`node`, crates/arkiv-golemdb/src/convert/query.rs:121](../crates/arkiv-golemdb/src/convert/query.rs#L121)
- e2e `NOT` test: `not_queries_over_a_live_node` in
  [bin/arkiv-reth/tests/e2e.rs](../bin/arkiv-reth/tests/e2e.rs)
- GolemDB `NOT` test, with entities that lack the attribute, hold another
  type or hold it unindexed: `not_matches_every_entity_the_predicate_does_not` in
  [crates/arkiv-golemdb/tests/query.rs](../crates/arkiv-golemdb/tests/query.rs)

**Tasks:**
- [x] Decide how GolemDB answers `NOT`: native support in GolemDB.
- [x] Implement it.
- [x] ~~Until it is supported, return a typed query error instead of `-32603`.~~
      Not needed: GolemDB supports it.
- [x] Run the query e2e tests on GolemDB, the `NOT` test included.

**Done when:** `NOT (rank = u256(30))` on a GolemDB-backed node returns the
full complement, and both `NOT` tests pass.

---

## Q2 — GolemDB treats `key` and `bytes32` as one type

**Status:** open · **Priority:** P1

**Spec:** a value predicate asserts the exact type. `parent = key(X)` never
matches a `bytes32`-typed `parent`.

**Code:** GolemDB stores a `key` as the same 32 fixed bytes as a `bytes32`,
so the adapter cannot tell them apart:
- `parent = key(X)` also matches a `bytes32`-typed `parent` holding `X`, and
  the reverse. The same holds for the range comparisons Q3 enabled:
  `parent > key(X)` also matches `bytes32`-typed `parent` values above `X`,
  and for `!=` (Q4): `parent != key(X)` also matches `bytes32`-typed ones
  other than `X`.
- `typeof(x) = bytes32` also finds `key`-typed attributes, and for now
  `typeof(x) = key` is mapped to the same `bytes32` presence test, so it also
  finds `bytes32`-typed attributes.
- A `key`-typed attribute reads back as `bytes32`.

**Where:**
- [`leaf`, crates/arkiv-golemdb/src/convert/query.rs:138](../crates/arkiv-golemdb/src/convert/query.rs#L138)
- GolemDB tests, ignored: `a_key_and_a_bytes32_are_different_types` in
  [crates/arkiv-golemdb/tests/query.rs](../crates/arkiv-golemdb/tests/query.rs), and
  `a_key_cell_reads_back_as_key` in
  [crates/arkiv-golemdb/src/tests.rs](../crates/arkiv-golemdb/src/tests.rs)

**Tasks:**
- [ ] Give `key` its own type in GolemDB, or carry the Arkiv type alongside
      the value so the adapter can filter on it.
- [x] Make `typeof(x) = key` answerable. For now it is the `bytes32` presence
      test, so it is answered but also matches `bytes32`-typed attributes.
- [x] Add a GolemDB test: an entity with a `bytes32` attribute and one with a
      `key` attribute holding the same bytes; each typed query finds only its
      own. It is ignored until GolemDB tells the two apart.

**Done when:** `key` and `bytes32` predicates never match each other's
attributes on GolemDB, `typeof(x) = key` works, a `key` attribute reads back
as `key`, and both tests pass.

---

## Q3 — Range operators only on numeric types

**Status:** done · **Priority:** P1

**Spec (operator × type matrix):** `< <= > >=` and `BETWEEN` work on every
type except `bytes`. Ordering is numeric for `i32` `u64` `u256` `dec`,
`false < true` for `bool`, and unsigned byte order for `str` (raw UTF-8, no
collation), `bytes32`, `addr` and `key`. The system-attribute table lists
`$key`, `$owner` and `$creator` as "all comparisons".

**Before:** range operators worked only on `i32`, `u64`, `u256` and `dec`.
The parser rejected them on `bool`, `str`, `bytes32`, `addr` and `key` with
`-32002 "… values have no ordering"`. The store's per-type index rules made
`bool`, `bytes32`, `addr` and `key` equality-only, and `str` equality and
prefix only.

**GolemDB check:** GolemDB (`golemdb-api` at `d910d14`) accepts range bounds
on every indexable cell type, which is every type except variable-length
`bytes` (`Bounds::try_new`). It runs a range as an ordered scan of the
attribute's index terms. A term is `name || 0x00 || type tag || value`, with
`bool`, unsigned, string and fixed-bytes values stored raw and strings not
length-prefixed, so byte order is the spec's order. A `bool` reaches GolemDB
as one byte, `0x00` or `0x01`. No adapter change was needed.

**Resolution:**
- Store: every indexed type is now `IndexClass::EqRange`, and `str` is
  `IndexClass::EqRangePrefix` (range and prefix). GolemDB applies these rules
  ([`TypeId::index_class`, crates/arkiv-interfaces/src/store.rs:258-268](../crates/arkiv-interfaces/src/store.rs#L258-L268),
  [`IndexClass`, crates/arkiv-interfaces/src/store.rs:270-293](../crates/arkiv-interfaces/src/store.rs#L270-L293)).
- Parser: `check_operator` is removed; every literal the language can write
  takes `< <= > >=`. `STARTSWITH` on a type other than `str` is still `-32002`.
- Docs: the `arkiv-query` crate and module docs, the `TYPE_ERROR` code docs
  and the store `TypeId` docs now describe the new rule.
- On GolemDB a `key` range also matches `bytes32` attributes of the same
  name; that is part of Q2.

**Tests:**
- Store conformance suite, part one, run on GolemDB:
  `query_range_follows_each_types_order` and
  `query_prefix_on_a_type_without_one_is_invalid` in
  [crates/arkiv-interfaces/src/store/conformance.rs](../crates/arkiv-interfaces/src/store/conformance.rs).
- GolemDB on disk, through the parser, including `$owner` and `$key`:
  `a_range_follows_the_order_of_every_type` in
  [crates/arkiv-golemdb/tests/query.rs](../crates/arkiv-golemdb/tests/query.rs).
- GolemDB adapter: `a_range_on_a_non_numeric_type_is_a_range_of_that_type` in
  [crates/arkiv-golemdb/src/convert/query.rs](../crates/arkiv-golemdb/src/convert/query.rs).
- Parser, including `$owner`, `$creator` and `$key`:
  `every_type_takes_every_comparison` and
  `ranges_are_allowed_on_the_system_attributes` in
  [crates/arkiv-query/src/parse/mod.rs](../crates/arkiv-query/src/parse/mod.rs).
- Live node (GolemDB): `query_operator_classes_over_a_live_node` in
  [bin/arkiv-reth/tests/e2e.rs](../bin/arkiv-reth/tests/e2e.rs) asserts `str`
  and `$key` ranges. Its error list now checks `STARTSWITH` on a `u256`
  instead of a range on a `str`.

**Tasks:**
- [x] Store: allow range on `bool`, `bytes32`, `addr`, `key` and `str`
      (`str` keeps prefix too).
- [x] GolemDB adapter: confirm GolemDB accepts range bounds for these types.
- [x] Parser: accept every type the spec lists.
- [x] Tests: GolemDB range queries on each type.
- [x] Update the tests that asserted the old behavior.

**Done when:** every row of the operator × type matrix behaves as specified
on GolemDB.

---

## Q4 — `!=` is rejected

**Status:** done · **Priority:** P2

**Spec:** `!=` is typed value-negation: the attribute is set and indexed as
that type, and its value differs. It is listed for every type except `bytes`.

**Before:** the parser rejected it on purpose with
`-32002 "!= is not part of the query language"`, and the AST had no variant
for it.

**Resolution:** a predicate of its own at every layer, not desugared to
`a < v OR a > v`, since GolemDB has it as one leaf (GolemDB #236).
- Parser: `!=` takes a value under the rules `=` does
  ([`Parser::parse_predicate`, crates/arkiv-query/src/parse/mod.rs](../crates/arkiv-query/src/parse/mod.rs)).
- AST and store: `Query::Neq` lowers to `CompareOp::Neq`, which every type `=`
  takes admits, so `bytes` is `InvalidQuery`
  ([`Query`, crates/arkiv-interfaces/src/query.rs](../crates/arkiv-interfaces/src/query.rs),
  [`CompareOp`, crates/arkiv-interfaces/src/store.rs](../crates/arkiv-interfaces/src/store.rs)).
- GolemDB: `golemdb::Filter::Neq`
  ([`leaf`, crates/arkiv-golemdb/src/convert/query.rs](../crates/arkiv-golemdb/src/convert/query.rs)).

It is not `NOT (a = v)`, the full complement, which also matches entities where
`a` is unset, unindexed or of another type.

**Cost:** GolemDB reads every distinct value of the type under the name, even
after a selective first child of an `AND`, where a `NOT (a = v)` reads one. On
an attribute with many values, `$key` above all, `!=` costs what a range over
all of them does.

**Tests:**
- Parser: `not_equal_is_a_typed_predicate`, `a_malformed_not_equal_is_refused`
  and `every_type_takes_every_comparison`.
- Lowering: `not_equal_is_either_side_of_its_value` and
  `not_equal_needs_an_attribute_of_its_type`.
- Every store: `query_neq_matches_other_values_of_the_same_type` in
  [crates/arkiv-interfaces/src/store/conformance.rs](../crates/arkiv-interfaces/src/store/conformance.rs).
- GolemDB adapter: `a_neq_is_golemdbs_neq`.
- GolemDB on disk, through the parser:
  `not_equal_matches_other_values_of_the_same_type`,
  `not_equal_runs_on_every_type`, `not_equal_leaves_out_only_its_own_string`,
  `not_equal_sorts_and_pages_like_any_filter`,
  `not_equal_follows_an_attribute_that_changes_type_or_index` and
  `not_and_not_equal_follow_patches_and_deletes` in
  [crates/arkiv-golemdb/tests/query.rs](../crates/arkiv-golemdb/tests/query.rs).
- Live node: `not_queries_over_a_live_node` and
  `not_queries_sort_and_page_over_a_live_node` in
  [bin/arkiv-reth/tests/e2e.rs](../bin/arkiv-reth/tests/e2e.rs).

**Done when:** `a != i32(3)` parses and matches exactly the entities with an
indexed `i32` `a` other than 3, on GolemDB.

---

## Q5 — `BETWEEN` is not implemented

**Status:** done · **Priority:** P2

**Spec:**
- `a BETWEEN lo AND hi` is inclusive at both ends, the same as
  `a >= lo AND a <= hi`.
- Both bounds must have the same type tag; mixed bounds are a type error
  (`-32002`).
- `lo > hi` matches nothing.
- The `AND` inside `BETWEEN` belongs to it:
  `a BETWEEN 1 AND 5 AND b = 2` is `(a BETWEEN 1 AND 5) AND b = 2`.
- `BETWEEN` is a keyword.

**Before:** it wasn't a keyword in the lexer and had no AST variant.
`a BETWEEN i32(1) AND i32(5)` failed with `-32001 expected a comparison
operator`, and `between = true` was accepted as an attribute name.

**Resolution:**
- Lexer: `BETWEEN` is a case-insensitive keyword
  ([`keyword_token`, crates/arkiv-query/src/lexer.rs:557-576](../crates/arkiv-query/src/lexer.rs#L557-L576)).
- Parser: after the attribute, `parse_between` takes `value AND value` itself,
  so the inner `AND` never reaches the conjunction
  ([`Parser::parse_between`, crates/arkiv-query/src/parse/mod.rs:345](../crates/arkiv-query/src/parse/mod.rs#L345)).
  Bounds of two types are `-32002` at the high bound, and each bound is held
  to a system attribute's type as any value is. An attribute named
  `between` is written quoted, `"between" = true`: no word is reserved (Q9).
- AST: `Query::Between { key, bounds: ValueRange }`. `ValueRange` has private
  fields and a constructor that refuses two types, so mixed bounds cannot be
  represented
  ([`ValueRange`, crates/arkiv-interfaces/src/query.rs:110](../crates/arkiv-interfaces/src/query.rs#L110)).
- Store: one `Test::Between { type_id, low, high }`, both bounds included,
  rather than a pair of comparisons. A type without a range is `InvalidQuery`
  ([`Test`, crates/arkiv-interfaces/src/store.rs:478](../crates/arkiv-interfaces/src/store.rs#L478)).
- GolemDB: one `Filter::Range` leaf with both sides `Included`. GolemDB takes
  inverted bounds as matching nothing, which is the spec's `lo > hi` rule. A
  sort takes its type from a `BETWEEN` as from a comparison
  ([`leaf`, crates/arkiv-golemdb/src/convert/query.rs:165](../crates/arkiv-golemdb/src/convert/query.rs#L165)).
- Docs: the `arkiv-query` crate docs and example, the parser's grammar
  summary, the lexer header and the `TYPE_ERROR` code docs.

**Tests:**
- Parser: `between_takes_two_bounds_of_one_type`, `between_owns_its_and`,
  `between_bounds_of_two_types_are_a_type_error`,
  `between_on_a_system_attribute_takes_its_type` and
  `between_needs_its_full_shape`; `between = true` in
  `a_bare_keyword_is_not_a_name_but_a_bare_type_name_is`; the spec's full worked
  example in `the_specs_example_query_parses`.
- Lowering: `between_is_one_test_with_both_bounds`,
  `between_includes_both_ends_and_orders_negatives` and
  `bounds_of_two_types_cannot_be_built` in
  [crates/arkiv-interfaces/src/query/filter.rs](../crates/arkiv-interfaces/src/query/filter.rs).
- Store conformance suite: `query_between_includes_both_bounds`.
- GolemDB adapter: `a_between_is_one_range_with_both_sides_included`, plus a
  `Between` case in the sort and invalid-query tests.
- GolemDB on disk, through the parser, queries and counts:
  `a_between_includes_both_bounds` in
  [crates/arkiv-golemdb/tests/query.rs](../crates/arkiv-golemdb/tests/query.rs).
- Live node (GolemDB): `query_operator_classes_over_a_live_node`
  asserts `BETWEEN` on `u256` and `str`, an inverted range, and the
  `-32002`/`-32001` errors for mixed bounds and `between = true`.

**Tasks:**
- [x] Lexer: add `BETWEEN` as a keyword.
- [x] Parser: `rangeTest`, with the inner `AND` taken by the predicate.
- [x] Type check: same tag on both bounds, else `-32002`.
- [x] AST variant (`Query::Between`), lowered to one store test and one
      GolemDB range.
- [x] `lo > hi` matches nothing on GolemDB, rather than erroring.
- [x] Reject `between` as an attribute name.
- [x] Use `BETWEEN` in `the_specs_example_query_parses`.

**Done when:** every `BETWEEN` row in the
[repro table](#repro-queries) gives the spec's result.

---

## Q6 — Untagged quoted strings accepted for system attributes

**Status:** decision · **Priority:** P3

**Spec:** every type other than `i32` must be explicitly tagged
(`$owner = addr(…)`), and the grammar's `value` has no bare string.

**Code:** `$owner = '0x…'`, `$creator = '0x…'` and `$key = '0x…'` are
accepted, for compatibility with how the JS SDK writes them.

**Where:** [`bare_str_value`, crates/arkiv-query/src/parse/mod.rs:673-694](../crates/arkiv-query/src/parse/mod.rs#L673-L694)

**Tasks:**
- [ ] Decide: document this in the spec, or remove it once the SDK sends the
      tagged form.

---

## Q7 — Type tags are case-insensitive

**Status:** decision · **Priority:** P3

**Spec:** keywords are case-insensitive and attribute names are
case-sensitive. The tags are listed in lowercase; their case-sensitivity isn't
stated (see S5).

**Code:**
- `I32(10)` and `typeof(x) = I32` are accepted.
- Tag names no longer collide with attribute names in any case: a tag is a
  tag only where one stands, so `Key`, `Str` and `KEY` are names (Q9).

**Where:**
- [`TypeTag::from_name`, crates/arkiv-query/src/lexer.rs:63-67](../crates/arkiv-query/src/lexer.rs#L63-L67)

**Tasks:**
- [ ] Decide whether tags are case-sensitive, and write it into the spec.
- [x] Allow `Key`, `Str` and similar as names (done in Q9, whatever the
      decision on tags).

---

## Q8 — `AND`/`OR` nesting capped at 4 levels

**Status:** decision · **Priority:** P3

**Spec:** node-local limits are allowed (`-32004`: "query length / predicate
count / nesting / bitmap-op budget"), but no figures are given.

**Code:** a query nesting `AND`/`OR` five levels deep is refused with
`-32004`. The other limits are 8 KiB of query text, 64 predicates and 32
levels of parentheses or `NOT`.

**Where:** [`MAX_AND_OR_DEPTH`, crates/arkiv-query/src/limits.rs:32](../crates/arkiv-query/src/limits.rs#L32)

**Tasks:**
- [ ] Decide whether 4 is enough for the SDK's use cases.
- [ ] State the node's limits in the spec or in node docs, so clients know
      what to expect.

---

## Q9 — Attributes named like keywords or type tags could not be queried

**Status:** done · **Priority:** P2

**Spec (before):** keywords and type tags "are not allowed as names". The
write path never enforced that: it checks the `Ident32` charset and the `$`
prefix, nothing else. So an entity could carry `key`, `addr`, `true` or
`Exists`, but the parser refused every query naming one, in a comparison,
`exists`, `typeof` or `ORDER BY`, and the language had no way to quote a
name.

**Resolution:** no word is reserved, anywhere.
- Lexer: `"…"` is a quoted user attribute name (`Token::QuotedName`): never a
  keyword, a type tag or an `ORDER BY` word, with a bare name's characters
  between the quotes, so nothing needs escaping
  ([`take_quoted_name`, crates/arkiv-query/src/lexer.rs:493](../crates/arkiv-query/src/lexer.rs#L493)).
- Parser: a quoted name stands wherever a user attribute does. Quotes are
  optional: `"level"` and `level` are the same query. The type-name check is
  gone from
  [`validate_user_name`, crates/arkiv-query/src/parse/mod.rs:775](../crates/arkiv-query/src/parse/mod.rs#L775),
  so `str = str('x')` names an attribute `str`. A bare keyword where a name
  belongs is still `-32001`, and the message shows the quoted form in the
  spelling written
  ([`keyword_as_name`, crates/arkiv-query/src/parse/mod.rs:490](../crates/arkiv-query/src/parse/mod.rs#L490)).
  `name = "Bob"` says how a string is written instead.
- Write path: no change. It never checked words. The `$` check stays: it keeps
  the engine-owned system cells out of clients' reach
  ([`check_triple_list`, crates/arkiv-reth-executor/src/decode.rs:244](../crates/arkiv-reth-executor/src/decode.rs#L244)).
- Spec: the grammar gains `userName = name | quotedName`, and the
  attribute-names section says no word is reserved.
- The words themselves are listed once, in
  [`arkiv_interfaces::query::words`](../crates/arkiv-interfaces/src/query/words.rs).
  A type tag is spelled as the type it writes, by `AttributeType::name`, so
  the tag list is built from those names. The lexer pairs each keyword with
  its token by position in the list, in an array sized by it, so a keyword
  without a token does not build. `each_word_of_the_spec_is_its_own_token`
  pins every spelling to its token or tag. Every test below reads the lists,
  and the integration tests take each word's sample value from
  `words::sample`.

**Tests:**
- Lexer: `a_quoted_word_is_always_a_name`,
  `a_quoted_name_takes_a_bare_names_characters`.
- Parser: the attribute-name tests in
  [crates/arkiv-query/src/parse/mod.rs:1766](../crates/arkiv-query/src/parse/mod.rs#L1766)
  walk every keyword, tag and `ORDER BY` word, in three spellings, through
  every predicate, presence test and sort, alone and combined, quoted and
  bare.
- Executor: `the_query_languages_words_are_ordinary_attribute_names` decodes
  them in creates, patches and tombstones.
- Store conformance suite:
  `cells_named_like_query_words_are_ordinary_cells` writes, reads, projects,
  matches and sorts them as cells.
- GolemDB on disk, through the parser:
  `attributes_named_like_query_words_are_queried_by_quoting_them` in
  [crates/arkiv-golemdb/tests/query.rs](../crates/arkiv-golemdb/tests/query.rs).
- Live node: `query_words_as_attribute_names_over_a_live_node` writes them as
  attributes and fields, reads them whole and through `select`, queries,
  sorts, counts, patches and unsets them.

---

## Spec text issues

Problems in [api-spec.md §4](api-spec.md#4-read-path--the-arkiv_query-language)
itself, to fix in the spec.

- [ ] **S1.** The grammar says `prefixTest = attrRef , STARTSWITH , strLit`,
      a bare `'ab'`, but the examples use `str('ab')`. The parser accepts only
      `str('ab')`.
- [ ] **S2.** `typeTag` includes `bool`, so `taggedLit` allows `bool(true)`,
      which the §2 table forbids ("bare `true` / `false` (no wrapper)").
- [ ] **S3.** `numLit`, `literalBody`, `letter`, `digit` and `utf8Char` are
      used in the grammar but never defined.
- [x] **S4.** The grammar section said type tags are "not globally reserved",
      but the attribute-names section banned them as names. Both now say no
      word is reserved (Q9).
- [ ] **S5.** Whether type tags are case-sensitive isn't stated (see Q7).
- [ ] **S6.** §6 gives parse-error `data` as `{ position, expected, got }`.
      The node sends `{ position, message }`
      ([`query_error`, crates/arkiv-reth-rpc/src/error.rs:12-23](../crates/arkiv-reth-rpc/src/error.rs#L12-L23)).
      Align one with the other.

## Out-of-date crate docs

- [x] **D1.** The crate docs in [crates/arkiv-query/src/lib.rs](../crates/arkiv-query/src/lib.rs)
      said `!=` is reserved. Rewritten with Q4. (The ordering paragraph was
      rewritten with Q3.)
- [ ] **D2.** The `Token::Int` doc in [crates/arkiv-query/src/lexer.rs](../crates/arkiv-query/src/lexer.rs)
      says "System attributes only", which is no longer true. (The lexer
      header, which called `EXISTS` and `TYPEOF` "reserved but
      unimplemented", was rewritten with Q5.)

---

## Repro queries

Re-run these to check progress. "Spec" is what §4 requires; "Current" is the
behavior as of the last update to this file. Hex values are elided: `addr`
takes 40 hex digits, and `key` and `bytes32` take 64.

| Query | Spec | Current | Source | Item |
|---|---|---|---|---|
| `a BETWEEN i32(1) AND i32(5)` | OK | OK (was `-32001`) | tests | Q5 ✓ |
| `a BETWEEN 1 AND 5 AND b = 2` | OK, `(a BETWEEN 1 AND 5) AND b = 2` | as the spec (was `-32001`) | tests | Q5 ✓ |
| `a BETWEEN i32(1) AND u64(5)` | `-32002` | `-32002` (was `-32001`) | tests | Q5 ✓ |
| `a BETWEEN 5 AND 1` | matches nothing | matches nothing (was `-32001`) | tests | Q5 ✓ |
| `between = true` | error (a bare keyword) | `-32001` (was OK) | tests | Q5 ✓ |
| `"between" = true` | OK | OK (was `-32001`) | tests | Q9 ✓ |
| `str = str('x')` | OK | OK (was `-32001`) | tests | Q9 ✓ |
| `* ORDER BY "and":str` | OK | OK (was `-32001`) | tests | Q9 ✓ |
| `a != i32(3)` | OK | OK (was `-32002`) | tests | Q4 ✓ |
| `name >= str('a')` | OK | OK (was `-32002`) | tests | Q3 ✓ |
| `flag > false` | OK | OK (was `-32002`) | tests | Q3 ✓ |
| `$owner > addr(0x…)` | OK | OK (was `-32002`) | tests | Q3 ✓ |
| `$key >= key(0x…)` | OK | OK (was `-32002`) | tests | Q3 ✓ |
| `h < bytes32(0x…)` | OK | OK (was `-32002`) | tests | Q3 ✓ |
| `NOT (rank = u256(30))`, GolemDB node | complement | complement (was `-32603`) | tests | Q1 ✓ |
| `parent = key(X)` against a `bytes32` `parent` = X, GolemDB node | no match | match | code | Q2 |
| `typeof(x) = key`, GolemDB node | `key`-typed `x` only | also finds `bytes32`-typed `x` (was `-32603`) | code | Q2 |
| `$owner = '0x…'` | error (must be tagged) | OK | parser | Q6 |
| `level = I32(10)` | unspecified | OK | parser | Q7 |
| `Key = true` | OK (names are case-sensitive) | OK (was `-32001`) | tests | Q9 ✓ |
| `a = 1 AND (b = 1 OR (c = 1 AND (d = 1 OR (e = 1 AND f = 1))))` | OK (no limit stated) | `-32004` | parser | Q8 |
| `desc STARTSWITH 'ab'` | OK per grammar | `-32002` | parser | S1 |

## Already conformant

Behavior that matches §4; keep it that way while fixing the items above.

- A bare boolean expression with no `WHERE`; `*` only as the whole query
  (`NOT *` and `(*)` are rejected).
- Precedence `NOT` > `AND` > `OR`; case-insensitive keywords; `--` comments.
- Untagged numbers are `i32`, including a leading `+`.
- Every literal rule in the §2 table: `i32` range, `u64` and `u256` in
  decimal or hex, `dec` with at most 18 places and no rounding, exactly 64 hex
  digits for `bytes32` and `key`, EIP-55 checks for `addr`, `str` with `''`
  escapes up to 128 bytes, no `bool(…)` wrapper.
- `STARTSWITH` only on `str`, as a raw byte prefix; on any other type it is
  an error.
- `< <= > >=` on every type except `bytes`, in the spec's order, on GolemDB
  (Q3).
- `!=` on every type except `bytes`, matching only an indexed attribute of the
  value's type with another value (Q4).
- `BETWEEN`, inclusive at both ends, with its own `AND`, one type for both
  bounds, and nothing matched when `lo > hi`; one GolemDB range (Q5).
- `exists` and `typeof` see only indexed user attributes and refuse `$` names.
- Names: `[A-Za-z][A-Za-z0-9_.\-]*`, at most 32 bytes, case-sensitive; `$`
  and `#` rejected; no word reserved, a keyword-named attribute written
  quoted (Q9).
- Exact-type, indexed-only matching, except `key` and `bytes32`, which GolemDB
  treats as one type (Q2).
- `$createdAt`, `$updatedAt` and `$creationFlags` are refused with a clear
  message.
