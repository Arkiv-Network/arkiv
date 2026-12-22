//! A query in Arkiv's query language, run against GolemDB on disk the way
//! `arkiv_query` runs it: parsed, taken node for node as a store filter,
//! answered by `Store::query` or `Store::count`, and read back as entities.
//!
//! The RPC also bounds every query to live entities, `AND $expiresAt >
//! block`: `a_count_combines_predicates` counts in that shape.

use arkiv_golemdb::{
    CellLimits, Genesis, GolemDbConfig, GolemDbStore, HashAlgorithm, PricingConfig, RecordLimits,
};
use arkiv_interfaces::constants::{MAX_ATTRIBUTE_NAME_BYTES, MAX_BYTES_VALUE_LEN, MAX_STR_BYTES};
use arkiv_interfaces::entity::{Attribute, AttributeValue, Entity};
use arkiv_interfaces::entity_records;
use arkiv_interfaces::entity_records::{MAX_RECORD_CELLS, MAX_RECORD_INDEXED_CELLS};
use arkiv_interfaces::query::Query as ArkivQuery;
use arkiv_interfaces::query::words::{self, sample};
use arkiv_interfaces::store::{CellChange, Filter, Page, Query, Sort, Store, StoreError};
use arkiv_rpc_types::method::MAX_PAGE_SIZE;
use tempfile::TempDir;

/// Arkiv's limits, as the node opens GolemDB with them.
fn config() -> GolemDbConfig {
    let limit = |bytes: usize| u32::try_from(bytes).unwrap();
    let limits = CellLimits {
        max_cell_name_len: limit(MAX_ATTRIBUTE_NAME_BYTES),
        max_str_len: limit(MAX_STR_BYTES),
        max_bytes_len: limit(MAX_BYTES_VALUE_LEN),
    };
    let record_limits = RecordLimits {
        max_cells: MAX_RECORD_CELLS as u64,
        max_indexed_cells: MAX_RECORD_INDEXED_CELLS as u64,
    };
    GolemDbConfig {
        host_schemas: vec![],
        genesis: Genesis::new(
            HashAlgorithm::Keccak256,
            limits,
            record_limits,
            0,
            None,
            PricingConfig::zero(),
        ),
        segments: vec![],
    }
}

/// Entity `n`, on `team`.
fn entity(n: u8, team: &str) -> Entity {
    Entity {
        key: [n; 32],
        owner: [n; 20],
        expires_at: 1_000,
        attributes: vec![Attribute::new("team", AttributeValue::Str(team.into()))],
        ..Entity::default()
    }
}

/// Entity `n`, carrying exactly `attributes`.
fn entity_with(n: u8, attributes: Vec<Attribute>) -> Entity {
    Entity {
        key: [n; 32],
        owner: [n; 20],
        expires_at: 1_000,
        attributes,
        ..Entity::default()
    }
}

/// A store holding `entities`, committed.
fn store_with(dir: &TempDir, entities: &[Entity]) -> GolemDbStore {
    let store = GolemDbStore::open(dir.path(), &config(), None).unwrap();
    let branch = store.begin(None).unwrap();
    for entity in entities {
        let cells = entity_records::to_cells(entity).unwrap();
        store
            .create(
                branch,
                entity_records::record_key(entity.key).unwrap(),
                cells,
                None,
            )
            .unwrap();
    }
    store.commit(branch).unwrap();
    store
}

/// `text` as the store filter `arkiv_query` runs it as.
fn filter(text: &str) -> Filter {
    Filter::from(&arkiv_query::parse(text).unwrap())
}

/// The entities that tell the reserved operators apart: two carrying `team` as
/// a `str`, one not carrying it at all, and one carrying it as an `i32`.
fn mixed_team_attribute() -> Vec<Entity> {
    vec![
        entity(1, "red"),
        entity(2, "blue"),
        entity_with(3, vec![Attribute::new("level", AttributeValue::Int(7))]),
        entity_with(4, vec![Attribute::new("team", AttributeValue::Int(7))]),
    ]
}

/// [`mixed_team_attribute`], and entity 5 carrying `team` unindexed: the
/// entities a negation tells apart.
fn mixed_team_attribute_and_an_unindexed_one() -> Vec<Entity> {
    let mut entities = mixed_team_attribute();
    entities.push(entity_with(
        5,
        vec![Attribute::unindexed(
            "team",
            AttributeValue::Str("red".into()),
        )],
    ));
    entities
}

/// The first byte of each matched record's key — the entity numbers, in page
/// order.
fn matched(store: &GolemDbStore, filter: Filter) -> Vec<u8> {
    let query = Query {
        filter,
        page: Page {
            offset: 0,
            limit: 10,
        },
        ..Query::default()
    };
    store
        .query(None, &query, None)
        .expect("GolemDB answers the query")
        .into_value()
        .records
        .iter()
        .map(|record| record.key.0[0])
        .collect()
}

#[test]
fn a_simple_query_returns_the_entities_it_matches() {
    let dir = TempDir::new().unwrap();
    let (red, blue, also_red) = (entity(1, "red"), entity(2, "blue"), entity(3, "red"));
    let store = store_with(&dir, &[red.clone(), blue, also_red.clone()]);

    let query = Query {
        filter: filter("team = str('red')"),
        page: Page {
            offset: 0,
            limit: 10,
        },
        ..Query::default()
    };
    let result = store
        .query(None, &query, None)
        .expect("GolemDB runs a one-predicate query")
        .into_value();
    let found: Vec<Entity> = result
        .records
        .iter()
        .map(|record| entity_records::from_record(record).unwrap())
        .collect();
    assert_eq!(found, [red, also_red]);
}

#[test]
fn a_simple_count_counts_the_entities_it_matches() {
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[entity(1, "red"), entity(2, "blue"), entity(3, "red")],
    );

    let count = |text| {
        store
            .count(None, &filter(text), None)
            .expect("GolemDB runs a one-predicate count")
            .into_value()
    };
    assert_eq!(count("team = str('red')"), 2);
    assert_eq!(count("team = str('blue')"), 1);
    assert_eq!(count("team = str('green')"), 0);
}

/// A page is `offset` matches in, `limit` long, over GolemDB's own order: the
/// order the entities were created in, not their keys' order, and they are
/// written out of key order here so the two differ. The pages partition the
/// matches: walking a limit at a time yields every match once, in that order,
/// and an offset past the last one is an empty page, not an error.
/// `total_matched` is the whole match set, independent of the page.
///
/// GolemDB caps a page at its own query limit; over that, a page is
/// `LimitExceeded` rather than a silent trim.
#[test]
fn a_query_pages_by_limit_and_offset() {
    let dir = TempDir::new().unwrap();
    let created = [
        entity(3, "red"),
        entity(1, "red"),
        entity(5, "red"),
        entity(2, "red"),
        entity(4, "red"),
    ];
    let store = store_with(&dir, &created);

    let page = |offset, limit, total_matched| {
        let query = Query {
            filter: filter("team = str('red')"),
            page: Page { offset, limit },
            total_matched,
            ..Query::default()
        };
        store
            .query(None, &query, None)
            .expect("GolemDB pages a one-predicate query")
            .into_value()
    };
    let keys = |offset, limit| {
        page(offset, limit, false)
            .records
            .iter()
            .map(|record| record.key.0[0])
            .collect::<Vec<u8>>()
    };

    // A limit that holds everything, in creation order, and one that holds
    // nothing left to hold.
    assert_eq!(keys(0, 10), [3, 1, 5, 2, 4]);
    assert!(keys(5, 10).is_empty());
    assert!(keys(9, 10).is_empty());

    // Successive pages partition the matches, in creation order.
    assert_eq!(keys(0, 2), [3, 1]);
    assert_eq!(keys(2, 2), [5, 2]);
    assert_eq!(keys(4, 2), [4]);
    assert!(keys(6, 2).is_empty());

    // An offset with no limit left over, and a limit of one.
    assert_eq!(keys(1, 3), [1, 5, 2]);
    assert_eq!(keys(0, 1), [3]);
    assert_eq!(keys(4, 1), [4]);

    // The count is the whole match set, not the page.
    assert_eq!(page(0, 2, true).total_matched, Some(5));
    assert_eq!(page(4, 2, true).total_matched, Some(5));
    // And it is absent unless asked for.
    assert_eq!(page(0, 2, false).total_matched, None);

    // A page over GolemDB's own query limit is a structural limit.
    let query = Query {
        filter: filter("team = str('red')"),
        page: Page {
            offset: 0,
            limit: 1_000,
        },
        ..Query::default()
    };
    assert_eq!(
        store
            .query(None, &query, None)
            .map(|page| page.into_value()),
        Err(StoreError::LimitExceeded)
    );
}

/// The largest page `arkiv_query` serves is one GolemDB runs: the RPC's
/// ceiling is GolemDB's own query limit, so a full page is never refused.
#[test]
fn the_largest_page_arkiv_query_serves_runs() {
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &[entity(1, "red")]);
    let query = Query {
        filter: filter("team = str('red')"),
        page: Page {
            offset: 0,
            limit: MAX_PAGE_SIZE,
        },
        ..Query::default()
    };
    assert_eq!(
        store
            .query(None, &query, None)
            .map(|page| page.into_value().records.len()),
        Ok(1)
    );
}

/// The fixture the two red tests below rest on, checked with operators that
/// work today: one attribute name carries two types at once, and a typed value
/// predicate sees only its own type. Without this, a failure there could be the
/// fixture rather than the missing operator.
#[test]
fn one_attribute_name_carries_two_types_at_once() {
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &mixed_team_attribute());

    assert_eq!(matched(&store, filter("team = str('red')")), [1]);
    assert_eq!(matched(&store, filter("team = i32(7)")), [4]);
    assert_eq!(matched(&store, filter("level = i32(7)")), [3]);
    // The `i32` holder is invisible to a `str` predicate, and vice versa.
    assert!(matched(&store, filter("team = str('7')")).is_empty());
}

/// `exists(attr)` matches every record carrying `attr`, whatever its type,
/// and only those: a record without the attribute does not match, and one
/// carrying it under another type does.
///
/// Lowers to a store presence test, which GolemDB answers with its own
/// `Exists` leaf.
#[test]
fn a_query_with_the_exists_operator_matches_the_records_that_have_the_attribute() {
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &mixed_team_attribute());

    // Type-blind: both `str` holders and the `i32` holder match.
    assert_eq!(matched(&store, filter("exists(team)")), [1, 2, 4]);
    // The entity that carries `level` instead is the only one `exists(level)`
    // matches.
    assert_eq!(matched(&store, filter("exists(level)")), [3]);
    // As one half of an AND whose other half is answerable today.
    assert_eq!(
        matched(&store, filter("exists(team) AND $expiresAt > u64(500)")),
        [1, 2, 4]
    );
    // No record carries both attributes.
    assert!(matched(&store, filter("exists(team) AND exists(level)")).is_empty());
}

/// `typeof(attr) = type` narrows presence to one type: it matches the records
/// carrying `attr` under exactly that type, so it splits the records that
/// `exists(attr)` matches together.
///
/// The same leaf as `exists`, narrowed to one type.
#[test]
fn a_query_with_the_typeof_operator_matches_the_records_whose_attribute_has_that_type() {
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &mixed_team_attribute());

    assert_eq!(matched(&store, filter("typeof(team) = str")), [1, 2]);
    assert_eq!(matched(&store, filter("typeof(team) = i32")), [4]);
    assert_eq!(matched(&store, filter("typeof(level) = i32")), [3]);
    // A type no record carries the attribute under matches nothing, rather
    // than failing.
    assert!(matched(&store, filter("typeof(team) = u64")).is_empty());
    // Narrower than a value predicate on the same attribute, and wider than
    // one on a single value.
    assert_eq!(
        matched(&store, filter("typeof(team) = str AND team = str('red')")),
        [1]
    );
}

/// A `key` and a `bytes32` are different types, even holding the same 32
/// bytes: `typeof` and a value predicate each find only their own.
#[test]
#[ignore = "GolemDB has no key type: it stores a key as a bytes32, so it cannot tell the two apart"]
fn a_key_and_a_bytes32_are_different_types() {
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[
            entity_with(
                1,
                vec![Attribute::new(
                    "parent",
                    AttributeValue::EntityKey([0xaa; 32]),
                )],
            ),
            entity_with(
                2,
                vec![Attribute::new(
                    "parent",
                    AttributeValue::Bytes32([0xaa; 32]),
                )],
            ),
        ],
    );

    let bytes = "aa".repeat(32);
    for (text, entity) in [
        ("typeof(parent) = key".to_string(), 1),
        ("typeof(parent) = bytes32".to_string(), 2),
        (format!("parent = key(0x{bytes})"), 1),
        (format!("parent = bytes32(0x{bytes})"), 2),
    ] {
        assert_eq!(matched(&store, filter(&text)), [entity], "{text}");
        assert_eq!(
            store
                .count(None, &filter(&text), None)
                .map(|count| count.into_value()),
            Ok(1),
            "{text}"
        );
    }
}

/// A range follows its type's order for the types that are not numbers:
/// `false < true`, and unsigned byte order for a `str`, a `bytes32` and an
/// `addr`, the system `$owner` and `$key` included.
#[test]
fn a_range_follows_the_order_of_every_type() {
    /// `N` bytes starting with `first`: `0x80` must sort above `0x7f`, which
    /// a sign bias would invert.
    fn starting_with<const N: usize>(first: u8) -> [u8; N] {
        let mut bytes = [0u8; N];
        bytes[0] = first;
        bytes
    }
    let hex = |first: u8, len: usize| format!("0x{first:02x}{}", "00".repeat(len - 1));

    let entities: Vec<Entity> = [
        (1, false, "a", 0x00),
        (2, true, "ab", 0x7f),
        (3, true, "b", 0x80),
    ]
    .into_iter()
    .map(|(n, flag, team, first)| {
        entity_with(
            n,
            vec![
                Attribute::new("flag", AttributeValue::Bool(flag)),
                Attribute::new("hash", AttributeValue::Bytes32(starting_with(first))),
                Attribute::new("team", AttributeValue::Str(team.into())),
                Attribute::new("who", AttributeValue::EthereumAddress(starting_with(first))),
            ],
        )
    })
    .collect();
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &entities);

    for (query, expected) in [
        ("flag > false".to_string(), [2, 3]),
        // A prefix sorts before the strings it starts.
        ("team > str('a')".to_string(), [2, 3]),
        ("team <= str('ab')".to_string(), [1, 2]),
        (format!("hash >= bytes32({})", hex(0x7f, 32)), [2, 3]),
        (format!("hash < bytes32({})", hex(0x80, 32)), [1, 2]),
        (format!("who >= addr({})", hex(0x7f, 20)), [2, 3]),
        (format!("$owner > addr(0x{})", "01".repeat(20)), [2, 3]),
        (format!("$key <= key(0x{})", "02".repeat(32)), [1, 2]),
    ] {
        assert_eq!(matched(&store, filter(&query)), expected, "{query}");
    }
}

/// `BETWEEN` includes both bounds, in the type's order, and matches nothing
/// when its low bound is above its high one. It counts as it queries, and
/// combines with the live-entity bound the RPC adds.
#[test]
fn a_between_includes_both_bounds() {
    let entities: Vec<Entity> = [(1, -5, "a"), (2, 0, "ab"), (3, 5, "b")]
        .into_iter()
        .map(|(n, level, team)| {
            entity_with(
                n,
                vec![
                    Attribute::new("level", AttributeValue::Int(level)),
                    Attribute::new("team", AttributeValue::Str(team.into())),
                ],
            )
        })
        .collect();
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &entities);

    for (query, expected) in [
        ("level BETWEEN -5 AND 0", vec![1, 2]),
        ("level BETWEEN 0 AND 0", vec![2]),
        ("level BETWEEN -6 AND 6", vec![1, 2, 3]),
        ("level BETWEEN 1 AND 4", vec![]),
        ("level BETWEEN 5 AND -5", vec![]),
        ("team BETWEEN str('a') AND str('ab')", vec![1, 2]),
        (
            "level BETWEEN -5 AND 5 AND $expiresAt > u64(999)",
            vec![1, 2, 3],
        ),
        ("level BETWEEN 0 AND 5 OR team = str('a')", vec![1, 2, 3]),
    ] {
        assert_eq!(matched(&store, filter(query)), expected, "{query}");
        let count = store
            .count(None, &filter(query), None)
            .expect("GolemDB counts the query")
            .into_value();
        assert_eq!(count, expected.len() as u64, "{query}");
    }
}

/// The shapes `arkiv_query` sends: bounded to live entities by an AND, ORs
/// and NOTs.
#[test]
fn a_count_combines_predicates() {
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[entity(1, "red"), entity(2, "blue"), entity(3, "red")],
    );

    let count = |text| {
        store
            .count(None, &filter(text), None)
            .map(|count| count.into_value())
    };
    assert_eq!(count("team = str('red') AND $expiresAt > u64(500)"), Ok(2));
    assert_eq!(count("team = str('red') AND $expiresAt > u64(1000)"), Ok(0));
    assert_eq!(count("team = str('red') OR team = str('blue')"), Ok(3));
    assert_eq!(count("team = str('blue') OR $expiresAt > u64(1000)"), Ok(1));
    assert_eq!(
        count("(team = str('red') OR team = str('blue')) AND $expiresAt > u64(500)"),
        Ok(3),
        "an AND of an OR, answered as written"
    );
    assert_eq!(count("NOT (team = str('red'))"), Ok(1));
    assert_eq!(
        count("$expiresAt > u64(500) AND NOT (team = str('red') OR team = str('green'))"),
        Ok(1),
        "a NOT after an AND's first child, as arkiv_query bounds one"
    );
}

/// `NOT` is the full complement: it matches every entity the predicate does
/// not, including those without the attribute, with another type there, or
/// with the attribute unindexed.
#[test]
fn not_matches_every_entity_the_predicate_does_not() {
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &mixed_team_attribute_and_an_unindexed_one());

    let text = "NOT (team = str('red'))";
    // 2 is blue, 3 has no `team`, 4 has an `i32` one, 5 has it unindexed.
    assert_eq!(matched(&store, filter(text)), [2, 3, 4, 5]);
    assert_eq!(
        store
            .count(None, &filter(text), None)
            .map(|count| count.into_value()),
        Ok(4)
    );
}

/// `!=` matches the entities holding the attribute, indexed, as the value's
/// type and with another value. The rest of what `NOT (attr = value)` matches,
/// entities without the attribute, with another type there or with it
/// unindexed, it does not. It counts as it queries.
#[test]
fn not_equal_matches_other_values_of_the_same_type() {
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &mixed_team_attribute_and_an_unindexed_one());

    // 1 is red, 2 is blue, 3 has no `team`, 4 has the `i32` 7, 5 has red
    // unindexed.
    for (query, expected) in [
        ("team != str('red')", vec![2]),
        ("team != str('green')", vec![1, 2]),
        ("team != i32(7)", vec![]),
        ("team != i32(8)", vec![4]),
        ("team != u64(8)", vec![]),
        ("nobody_has_this != str('red')", vec![]),
        ("NOT (team != str('red'))", vec![1, 3, 4, 5]),
        ("team != str('red') AND team != str('blue')", vec![]),
        ("team != str('red') OR team != i32(8)", vec![2, 4]),
        // Bounded to live entities, as `arkiv_query` bounds one.
        ("team != str('red') AND $expiresAt > u64(500)", vec![2]),
        ("team != str('red') AND $expiresAt > u64(1000)", vec![]),
    ] {
        assert_eq!(matched(&store, filter(query)), expected, "{query}");
        let count = store
            .count(None, &filter(query), None)
            .expect("GolemDB counts the query")
            .into_value();
        assert_eq!(count, expected.len() as u64, "{query}");
    }
}

/// Every type the language writes takes `!=`, at both ends of its order too,
/// where GolemDB has nothing on one side of the value to read. It matches what
/// `a < v OR a > v` does. Entities 1 to 3 hold the lowest, a middle and the
/// highest value of each type, `str` aside, which has no highest; 4 holds
/// none of them.
#[test]
fn not_equal_runs_on_every_type() {
    /// `first`, then 31 bytes of `rest`: the ends of the 32-byte integers.
    fn word(first: u8, rest: u8) -> [u8; 32] {
        let mut word = [rest; 32];
        word[0] = first;
        word
    }
    let hex = |byte: u8, len: usize| format!("0x{}", format!("{byte:02x}").repeat(len));
    let holding = |n: u8, level, height, amount, score, name: &str, byte: u8| {
        entity_with(
            n,
            vec![
                Attribute::new("amount", AttributeValue::U256(amount)),
                Attribute::new("hash", AttributeValue::Bytes32([byte; 32])),
                Attribute::new("height", AttributeValue::U64(height)),
                Attribute::new("level", AttributeValue::Int(level)),
                Attribute::new("name", AttributeValue::Str(name.into())),
                Attribute::new("parent", AttributeValue::EntityKey([byte; 32])),
                Attribute::new("score", AttributeValue::Decimal(score)),
                Attribute::new("who", AttributeValue::EthereumAddress([byte; 20])),
            ],
        )
    };
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[
            holding(1, i32::MIN, 0, [0; 32], word(0x80, 0), "", 0x00),
            holding(2, 0, 7, word(0, 7), [0; 32], "ab", 0x7f),
            holding(
                3,
                i32::MAX,
                u64::MAX,
                [0xff; 32],
                word(0x7f, 0xff),
                "b",
                0xff,
            ),
            entity_with(4, vec![Attribute::new("flag", AttributeValue::Bool(true))]),
        ],
    );

    // A `dec` is a 256-bit integer of 18 decimal places.
    let score = |sign: &str, last: u8| {
        format!(
            "dec({sign}57896044618658097711785492504343953926634992332820282019728\
             .79200395656481996{last})"
        )
    };
    for (name, [low, middle, high]) in [
        (
            "level",
            [i32::MIN, 0, i32::MAX].map(|level| format!("i32({level})")),
        ),
        (
            "height",
            [0, 7, u64::MAX].map(|height| format!("u64({height})")),
        ),
        (
            "amount",
            [
                hex(0, 32),
                format!("0x00{}", "07".repeat(31)),
                hex(0xff, 32),
            ]
            .map(|amount| format!("u256({amount})")),
        ),
        ("score", [score("-", 8), "dec(0)".into(), score("", 7)]),
        ("name", ["", "ab", "b"].map(|name| format!("str('{name}')"))),
        (
            "hash",
            [0x00, 0x7f, 0xff].map(|byte| format!("bytes32({})", hex(byte, 32))),
        ),
        (
            "parent",
            [0x00, 0x7f, 0xff].map(|byte| format!("key({})", hex(byte, 32))),
        ),
        (
            "who",
            [0x00, 0x7f, 0xff].map(|byte| format!("addr({})", hex(byte, 20))),
        ),
    ] {
        for (value, expected) in [(low, [2, 3]), (middle, [1, 3]), (high, [1, 2])] {
            let found = |text: String| matched(&store, filter(&text));
            assert_eq!(
                found(format!("{name} != {value}")),
                expected,
                "{name} != {value}"
            );
            assert_eq!(
                found(format!("{name} < {value} OR {name} > {value}")),
                expected,
                "either side of {name} = {value}"
            );
        }
    }
    // Minus zero is zero.
    assert_eq!(matched(&store, filter("score != dec(-0)")), [1, 3]);
    assert_eq!(matched(&store, filter("flag != false")), [4]);
    assert!(matched(&store, filter("flag != true")).is_empty());

    // Every entity carries the system attributes, so there `!=` is the
    // complement of `=`. Each owner is `[n; 20]`.
    for query in [
        format!("$owner != addr({})", hex(0x02, 20)),
        format!("$key != key({})", hex(0x02, 32)),
    ] {
        assert_eq!(matched(&store, filter(&query)), [1, 3, 4], "{query}");
    }
    assert!(matched(&store, filter("$expiresAt != u64(1000)")).is_empty());
    assert_eq!(
        matched(&store, filter("$expiresAt != u64(1)")),
        [1, 2, 3, 4]
    );
}

/// A string `!=` leaves out that string alone: not those it starts or that
/// start it, nor another case of it. The longest string and a non-ASCII one
/// compare as any other.
#[test]
fn not_equal_leaves_out_only_its_own_string() {
    let longest = "z".repeat(MAX_STR_BYTES);
    let teams = ["AB", "a", "ab", "abc", "é", longest.as_str()];
    let entities: Vec<Entity> = (1..).zip(teams).map(|(n, team)| entity(n, team)).collect();
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &entities);

    for (n, team) in (1..).zip(teams) {
        let others: Vec<u8> = (1..=6).filter(|other| *other != n).collect();
        let text = format!("team != str('{team}')");
        assert_eq!(matched(&store, filter(&text)), others, "{text}");
    }
}

/// `!=` sorts and pages like any filter. An entity it matches may lack the
/// sort attribute, and sorts below every value; sorted by the attribute it
/// tests, every match has one. Unsorted, the matches come in creation order,
/// whichever side of the value theirs is on. Pages partition the matches, and
/// the total is all of them whatever the page.
#[test]
fn not_equal_sorts_and_pages_like_any_filter() {
    let member = |n, team: &str, rank: Option<i32>| {
        let mut attributes: Vec<Attribute> = rank
            .map(|rank| Attribute::new("rank", AttributeValue::Int(rank)))
            .into_iter()
            .collect();
        attributes.push(Attribute::new("team", AttributeValue::Str(team.into())));
        entity_with(n, attributes)
    };
    let dir = TempDir::new().unwrap();
    // Created out of key order, and with ranks on both sides of 20.
    let store = store_with(
        &dir,
        &[
            member(3, "red", Some(30)),
            member(1, "blue", Some(20)),
            member(5, "green", Some(10)),
            member(2, "red", None),
            entity_with(4, vec![Attribute::new("rank", AttributeValue::Int(40))]),
            member(6, "red", Some(20)),
        ],
    );

    // 1 is blue, and 4 has no `team`. 2 has no rank.
    let by_rank = "team != str('blue') ORDER BY rank:i32";
    assert_eq!(sorted_page(&store, by_rank, 0, 10), [2, 5, 6, 3]);
    assert_eq!(sorted_page(&store, by_rank, 0, 3), [2, 5, 6]);
    assert_eq!(sorted_page(&store, by_rank, 3, 3), [3]);
    assert_eq!(
        sorted_page(&store, &format!("{by_rank} DESC"), 0, 10),
        [3, 6, 5, 2]
    );
    assert_eq!(
        sorted_page(&store, "rank != 20 ORDER BY rank:i32 DESC", 0, 10),
        [4, 3, 5]
    );

    for (offset, limit, expected) in [
        (0, 10, vec![3, 5, 4]),
        (0, 2, vec![3, 5]),
        (2, 2, vec![4]),
        (3, 2, vec![]),
    ] {
        let query = Query {
            filter: filter("rank != 20"),
            page: Page { offset, limit },
            total_matched: true,
            ..Query::default()
        };
        let page = store
            .query(None, &query, None)
            .expect("GolemDB pages a `!=`")
            .into_value();
        let found: Vec<u8> = page.records.iter().map(|r| r.key.0[0]).collect();
        assert_eq!(found, expected, "{limit} from {offset}");
        assert_eq!(page.total_matched, Some(3), "{limit} from {offset}");
    }
}

/// A patch moves a record in or out of a `!=` by the attribute's value, its
/// type, or whether it is indexed, once it commits. As any query, a `!=` runs
/// at the head only.
#[test]
fn not_equal_follows_an_attribute_that_changes_type_or_index() {
    let level = |n, level| entity_with(n, vec![Attribute::new("level", level)]);
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[
            level(1, AttributeValue::Int(1)),
            level(2, AttributeValue::Int(2)),
            level(3, AttributeValue::Int(3)),
            level(4, AttributeValue::Int(4)),
        ],
    );
    let before = store.head();
    let not_one = filter("level != 1");
    assert_eq!(matched(&store, not_one.clone()), [2, 3, 4]);

    let branch = store.begin(None).unwrap();
    for (n, changed) in [
        (1, Attribute::new("level", AttributeValue::Int(9))),
        (2, Attribute::new("level", AttributeValue::U64(2))),
        (3, Attribute::unindexed("level", AttributeValue::Int(3))),
        (4, Attribute::new("level", AttributeValue::Int(1))),
    ] {
        let (name, cell) = entity_records::to_cells(&entity_with(n, vec![changed]))
            .unwrap()
            .into_iter()
            .find(|(name, _)| name == "level")
            .expect("the level cell");
        store
            .patch(
                branch,
                entity_records::record_key([n; 32]).unwrap(),
                None,
                vec![(name, CellChange::Set(cell))],
                None,
            )
            .unwrap();
    }
    assert_eq!(
        matched(&store, not_one.clone()),
        [2, 3, 4],
        "a query sees no uncommitted write"
    );
    store.commit(branch).unwrap();

    // 1 holds 9 now, 2 a `u64`, 3 an unindexed 3, and 4 the value left out.
    assert_eq!(matched(&store, not_one.clone()), [1]);
    assert_eq!(matched(&store, filter("level != u64(1)")), [2]);
    assert_eq!(
        store
            .count(Some(before), &not_one, None)
            .map(|count| count.into_value()),
        Err(StoreError::HandleInvalid),
        "a past commit is not queried"
    );
}

/// `NOT exists(attr)` matches the entities without `attr` indexed, those
/// carrying it unindexed included: `exists` sees indexed attributes only.
/// `NOT typeof(attr) = type` also matches those carrying it as another type.
#[test]
fn not_negates_presence_and_type_tests() {
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &mixed_team_attribute_and_an_unindexed_one());

    // 3 has no `team`, 5 has it unindexed.
    assert_eq!(matched(&store, filter("NOT exists(team)")), [3, 5]);
    // 4 has it as an `i32`.
    assert_eq!(matched(&store, filter("NOT typeof(team) = str")), [3, 4, 5]);
    assert_eq!(
        matched(&store, filter("NOT typeof(team) = i32")),
        [1, 2, 3, 5]
    );
}

/// `NOT` over a range, a `BETWEEN` and the system attributes is the
/// complement of each, the entities without the attribute included. A
/// predicate every entity matches leaves the complement empty.
#[test]
fn not_negates_ranges_and_system_attributes() {
    let ranked = |n, rank| entity_with(n, vec![Attribute::new("rank", AttributeValue::U64(rank))]);
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[
            ranked(1, 10),
            ranked(2, 20),
            // Expires after the rest.
            Entity {
                expires_at: 2_000,
                ..ranked(3, 30)
            },
            ranked(4, 40),
            ranked(5, 50),
            // No rank.
            entity(6, "red"),
        ],
    );
    let not = |text: &str| matched(&store, filter(&format!("NOT ({text})")));

    assert_eq!(not("rank > u64(30)"), [1, 2, 3, 6]);
    assert_eq!(not("rank BETWEEN u64(20) AND u64(40)"), [1, 5, 6]);
    // Each owner is `[n; 20]`.
    assert_eq!(
        not(&format!("$owner = addr(0x{})", "02".repeat(20))),
        [1, 3, 4, 5, 6]
    );
    assert_eq!(not("$expiresAt > u64(1500)"), [1, 2, 4, 5, 6]);
    assert!(
        not("$expiresAt > u64(0)").is_empty(),
        "every entity matches, so none is in the complement"
    );
}

/// `NOT` follows the records as they change. A patch that moves a record out
/// of the predicate's matches puts it in the complement, whether it changes
/// the value or removes the attribute, and a deleted record leaves it. `!=`
/// follows them too, but a record that lost the attribute is not one of its.
#[test]
fn not_and_not_equal_follow_patches_and_deletes() {
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[
            entity(1, "red"),
            entity(2, "red"),
            entity(3, "red"),
            entity(4, "blue"),
        ],
    );
    let text = "NOT (team = str('red'))";
    assert_eq!(matched(&store, filter(text)), [4]);
    assert_eq!(matched(&store, filter("team != str('red')")), [4]);

    let key = |n: u8| entity_records::record_key([n; 32]).unwrap();
    let (team, blue) = entity_records::to_cells(&entity(1, "blue"))
        .unwrap()
        .into_iter()
        .find(|(name, _)| name == "team")
        .expect("the team cell");
    let branch = store.begin(None).unwrap();
    store
        .patch(
            branch,
            key(1),
            None,
            vec![(team.clone(), CellChange::Set(blue))],
            None,
        )
        .unwrap();
    store
        .patch(branch, key(2), None, vec![(team, CellChange::Remove)], None)
        .unwrap();
    store.delete(branch, key(4), None, None).unwrap();
    store.commit(branch).unwrap();

    // 1 is blue now, 2 has no `team` any more, and 4 is gone.
    assert_eq!(matched(&store, filter(text)), [1, 2]);
    assert_eq!(matched(&store, filter("team != str('red')")), [1]);
    assert_eq!(
        store
            .count(None, &filter(text), None)
            .map(|count| count.into_value()),
        Ok(2)
    );
    assert_eq!(matched(&store, filter("team = str('red')")), [3]);
}

/// `*` is every entity, which GolemDB answers as the records carrying `$key`:
/// alone, and bounded to live entities the way `arkiv_query` bounds it.
#[test]
fn star_matches_every_entity() {
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[entity(1, "red"), entity(2, "blue"), entity(3, "red")],
    );
    let live_at = |block: u64| {
        let bound = arkiv_query::parse(&format!("$expiresAt > u64({block})")).unwrap();
        Filter::from(&ArkivQuery::And(vec![ArkivQuery::All, bound]))
    };
    let count = |filter: &Filter| store.count(None, filter, None).map(|n| n.into_value());

    assert_eq!(count(&filter("*")), Ok(3));
    assert_eq!(count(&live_at(500)), Ok(3));
    assert_eq!(count(&live_at(1_000)), Ok(0), "every entity has expired");
    assert_eq!(matched(&store, live_at(500)), [1, 2, 3]);
}

/// `text`, a whole query string, as the store query `arkiv_query` runs: its
/// filter, its `ORDER BY` as the sort, and one page of `limit` from `offset`.
/// The entity numbers of that page, in page order.
fn sorted_page(store: &GolemDbStore, text: &str, offset: u64, limit: u64) -> Vec<u8> {
    let statement = arkiv_query::parse_statement(text).unwrap();
    let query = Query {
        filter: Filter::from(&statement.filter),
        sort: statement.order.as_ref().map(Sort::from),
        page: Page { offset, limit },
        ..Query::default()
    };
    store
        .query(None, &query, None)
        .expect("GolemDB answers the sorted query")
        .into_value()
        .records
        .iter()
        .map(|record| record.key.0[0])
        .collect()
}

/// `ORDER BY` through the parser: the attribute read as the type it names,
/// an entity without a value of that type below every value, so first
/// ascending and last descending, and ties in creation order either way. The
/// entities are created in key order, so creation order is key order here.
/// Pages take the sorted matches in turn.
#[test]
fn order_by_sorts_by_one_attribute_read_as_one_type() {
    let ranked = |n, rank: AttributeValue| {
        entity_with(
            n,
            vec![
                Attribute::new("rank", rank),
                Attribute::new("team", AttributeValue::Str("red".into())),
            ],
        )
    };
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[
            ranked(1, AttributeValue::U64(20)),
            ranked(2, AttributeValue::U64(10)),
            // No rank at all, and a rank that is not a `u64`.
            entity(3, "red"),
            ranked(4, AttributeValue::Int(5)),
            // Ties with 2.
            ranked(5, AttributeValue::U64(10)),
            ranked(6, AttributeValue::U64(30)),
        ],
    );
    let red = |order: &str| format!("team = str('red') ORDER BY {order}");

    assert_eq!(
        sorted_page(&store, &red("rank:u64"), 0, 10),
        [3, 4, 2, 5, 1, 6]
    );
    assert_eq!(
        sorted_page(&store, &red("rank:u64 DESC"), 0, 10),
        [6, 1, 2, 5, 3, 4]
    );
    // Read as an `i32`, only 4 has a value, and the rest keep creation order.
    assert_eq!(
        sorted_page(&store, &red("rank:i32 DESC"), 0, 10),
        [4, 1, 2, 3, 5, 6]
    );
    // Pages partition the sorted matches.
    for (offset, page) in [(0, [6, 1]), (2, [2, 5]), (4, [3, 4])] {
        assert_eq!(
            sorted_page(&store, &red("rank:u64 DESC"), offset, 2),
            page,
            "page at {offset}"
        );
    }
    // A system attribute sorts as the type it holds: each owner is `[n; 20]`.
    assert_eq!(
        sorted_page(&store, &red("$owner DESC"), 0, 10),
        [6, 5, 4, 3, 2, 1]
    );
}

/// A `NOT` sorts and pages like any filter. Its complement holds entities
/// without the sort attribute, which sort below every value: first ascending,
/// last descending. Pages partition the sorted matches, and the total is the
/// whole complement whatever the page.
#[test]
fn not_sorts_and_pages_like_any_filter() {
    let ranked = |n, rank: AttributeValue, team: &str| {
        entity_with(
            n,
            vec![
                Attribute::new("rank", rank),
                Attribute::new("team", AttributeValue::Str(team.into())),
            ],
        )
    };
    let dir = TempDir::new().unwrap();
    let store = store_with(
        &dir,
        &[
            ranked(1, AttributeValue::U64(20), "red"),
            ranked(2, AttributeValue::U64(10), "green"),
            // No rank, and a rank that is not a `u64`.
            entity(3, "green"),
            ranked(4, AttributeValue::U64(40), "red"),
            ranked(5, AttributeValue::U64(30), "green"),
            ranked(6, AttributeValue::Int(5), "green"),
        ],
    );
    let not_red = |order: &str| format!("NOT (team = str('red')) ORDER BY {order}");

    assert_eq!(
        sorted_page(&store, &not_red("rank:u64"), 0, 10),
        [3, 6, 2, 5]
    );
    assert_eq!(
        sorted_page(&store, &not_red("rank:u64 DESC"), 0, 10),
        [5, 2, 3, 6]
    );
    for (offset, page) in [(0, vec![5, 2]), (2, vec![3, 6]), (4, vec![])] {
        assert_eq!(
            sorted_page(&store, &not_red("rank:u64 DESC"), offset, 2),
            page,
            "page at {offset}"
        );
    }
    let total = |offset| {
        let query = Query {
            filter: filter("NOT (team = str('red'))"),
            page: Page { offset, limit: 2 },
            total_matched: true,
            ..Query::default()
        };
        store
            .query(None, &query, None)
            .expect("GolemDB pages a NOT")
            .into_value()
            .total_matched
    };
    assert_eq!(total(0), Some(4));
    assert_eq!(total(2), Some(4));
}

/// No attribute name is reserved, from the parser to GolemDB's indexes.
/// Entities 1 to 3 carry every word as an indexed attribute; entity 4 carries
/// every word as an unindexed field, holding entity 2's values, which no query
/// sees; entity 5 carries every word uppercased, holding entity 2's values: a
/// different name, as names are case-sensitive.
///
/// Quoted, every word is reachable by every operator, presence test and sort;
/// a type tag or a clause word is reachable bare too, to the same effect.
/// Reading the words back, whole and projected, is the store conformance
/// suite's to check, which GolemDB runs.
#[test]
fn attributes_named_like_query_words_are_queried_by_quoting_them() {
    let indexed = |n: u8| -> Vec<Attribute> {
        words::all()
            .map(|word| Attribute::new(word, sample::value(word, n)))
            .collect()
    };
    let fields: Vec<Attribute> = words::all()
        .map(|word| Attribute::unindexed(word, sample::value(word, 2)))
        .collect();
    let uppercased: Vec<Attribute> = words::all()
        .map(|word| Attribute::new(word.to_ascii_uppercase(), sample::value(word, 2)))
        .collect();
    let entities = [
        entity_with(1, indexed(1)),
        entity_with(2, indexed(2)),
        entity_with(3, indexed(3)),
        entity_with(4, fields),
        entity_with(5, uppercased),
    ];
    let dir = TempDir::new().unwrap();
    let store = store_with(&dir, &entities);

    for word in words::all() {
        let name = format!("\"{word}\"");
        let upper = format!("\"{}\"", word.to_ascii_uppercase());
        let (tag, one, two, three) = (
            sample::attr_type(word).name(),
            sample::literal(word, 1),
            sample::literal(word, 2),
            sample::literal(word, 3),
        );
        let mut cases = vec![
            (format!("{name} = {two}"), vec![2]),
            (format!("{name} != {two}"), vec![1, 3]),
            (format!("{name} >= {two}"), vec![2, 3]),
            (format!("{name} < {two}"), vec![1]),
            (format!("{name} BETWEEN {one} AND {two}"), vec![1, 2]),
            (format!("{name} = {one} OR {name} = {three}"), vec![1, 3]),
            (format!("exists({name})"), vec![1, 2, 3]),
            (format!("typeof({name}) = {tag}"), vec![1, 2, 3]),
            (format!("exists({name}) AND {name} > {one}"), vec![2, 3]),
            (format!("{upper} = {two}"), vec![5]),
            (format!("{upper} != {one}"), vec![5]),
            (format!("exists({upper})"), vec![5]),
        ];
        if tag == "str" {
            cases.push((format!("{name} STARTSWITH str('v')"), vec![1, 2, 3]));
        }
        for (text, expected) in cases {
            assert_eq!(matched(&store, filter(&text)), expected, "{text}");
        }
        assert_eq!(
            sorted_page(
                &store,
                &format!("exists({name}) ORDER BY {name}:{tag} DESC"),
                0,
                10
            ),
            [3, 2, 1],
            "{word}: sorted by"
        );
        assert_eq!(
            store
                .count(None, &filter(&format!("{name} > {one}")), None)
                .map(|n| n.into_value()),
            Ok(2),
            "{word}: counted"
        );
    }

    // Bare, the words read by position name the same attributes.
    for word in words::positional() {
        let (tag, two) = (sample::attr_type(word).name(), sample::literal(word, 2));
        assert_eq!(
            matched(&store, filter(&format!("{word} = {two}"))),
            [2],
            "{word}"
        );
        assert_eq!(
            matched(&store, filter(&format!("{word} != {two}"))),
            [1, 3],
            "{word}"
        );
        assert_eq!(
            matched(&store, filter(&format!("typeof({word}) = {tag}"))),
            [1, 2, 3],
            "{word}"
        );
        assert_eq!(
            sorted_page(
                &store,
                &format!("{word} >= {two} ORDER BY {word}:{tag} DESC"),
                0,
                10
            ),
            [3, 2],
            "{word}"
        );
    }

    // Every word in one query, each matched on entity 2's value, sorted by a
    // keyword-named attribute.
    let all = words::all()
        .map(|word| format!("\"{word}\" = {}", sample::literal(word, 2)))
        .collect::<Vec<_>>()
        .join(" AND ");
    assert_eq!(matched(&store, filter(&all)), [2]);
    let every_entity = format!(
        "exists(\"and\") AND exists(\"or\") AND typeof(\"typeof\") = {} \
         ORDER BY \"and\":{} DESC",
        sample::attr_type("typeof").name(),
        sample::attr_type("and").name(),
    );
    assert_eq!(sorted_page(&store, &every_entity, 0, 10), [3, 2, 1]);
}
