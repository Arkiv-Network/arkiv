//! Queries: the query language.

mod filter;
mod order;
pub mod words;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::entity::{AttributeType, AttributeValue};

/// A query — a tree of predicates over an entity's attributes.
///
/// The leaves compare one attribute (`key`) against a typed [`AnnotVal`]. The
/// branches (`And`/`Or`/`Not`) combine them.
///
/// Every leaf carries a *typed* value, and a predicate matches only an attribute
/// of that same type: `level >= i32(10)` never matches a `u256`-typed `level`.
/// The host gets this for free — the type is mixed into the index key — but it is
/// the language's rule, not an implementation detail.
///
/// `attr != value` is such a leaf too, [`Neq`](Self::Neq), and so not the
/// complement of [`Eq`](Self::Eq): `NOT (attr = value)` is, and also matches
/// entities without the attribute or with another type there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    /// Matches every live entity (`*`).
    All,
    /// Matches entities whose `key` equals `value`.
    Eq { key: AnnotKey, value: AnnotVal },
    /// Matches entities whose `key` holds a value of `value`'s type other than
    /// `value` — the `!=` operator.
    Neq { key: AnnotKey, value: AnnotVal },
    /// Matches entities whose `key` is greater than `value`.
    Gt { key: AnnotKey, value: AnnotVal },
    /// Matches entities whose `key` is greater than or equal to `value`.
    Gte { key: AnnotKey, value: AnnotVal },
    /// Matches entities whose `key` is less than `value`.
    Lt { key: AnnotKey, value: AnnotVal },
    /// Matches entities whose `key` is less than or equal to `value`.
    Lte { key: AnnotKey, value: AnnotVal },
    /// Matches entities whose `key` lies within `bounds`, inclusive at both
    /// ends — the `BETWEEN` operator.
    Between { key: AnnotKey, bounds: ValueRange },
    /// Matches entities whose `key` starts with `value` — the `STARTSWITH`
    /// operator, a raw UTF-8 byte prefix with no normalization.
    StartsWith { key: AnnotKey, value: AnnotVal },
    /// Matches entities that carry the user attribute `name` as an **indexed**
    /// attribute, without comparing its value — the `exists(name)` and
    /// `typeof(name) = tag` operators.
    ///
    /// A name rather than an [`AnnotKey`]: every entity carries the system
    /// attributes, so the language asks this of user attributes only.
    Exists {
        name: String,
        attr_type: Option<AttributeType>,
    },
    /// Matches entities satisfying every subquery. A chain of one connective
    /// is one node, `a AND b AND c` an `And` of three, so a node is only as
    /// deep as the query nests; the parser builds it with two or more.
    And(Vec<Query>),
    /// Matches entities satisfying some subquery. One node per chain, as
    /// [`And`](Self::And).
    Or(Vec<Query>),
    /// Matches entities not satisfying the subquery — the full complement,
    /// evaluated against the live-entity set.
    Not(Box<Query>),
}

/// What a predicate matches on: a built-in field, or a user attribute by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnotKey {
    BuiltIn(BuiltIn),
    User(String),
}

/// The built-in (`$`-prefixed) fields you can query by name.
///
/// Each is stored under its [`annotations`](crate::entity::annotations) constant,
/// which carries the same name: the language and the store spell every system
/// attribute alike. What this enum adds is which of them are queryable at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltIn {
    /// `$owner` — the current owner's address.
    Owner,
    /// `$creator` — the creating address, immutable.
    Creator,
    /// `$key` — the entity key.
    Key,
    /// `$expiresAt` — the expiry block.
    ExpiresAt,
}

/// A value a predicate compares against.
///
/// It is exactly the stored [`AttributeValue`], so a predicate and the attribute it
/// matches speak one type system: a value of one type never matches an attribute
/// of another. Except on GolemDB, which stores `key` and `bytes32` as one type, so
/// a value of either matches both.
pub type AnnotVal = AttributeValue;

/// The bounds of a [`Query::Between`]: a low and a high value of one type,
/// both included. A `low` above `high` admits no value, and matches nothing.
///
/// The fields are private, so bounds of two types cannot be built: the
/// language makes them a type error, and no attribute could hold both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueRange {
    low: AnnotVal,
    high: AnnotVal,
}

impl ValueRange {
    /// `low` to `high`, or `None` when the two are not of one type.
    pub fn new(low: AnnotVal, high: AnnotVal) -> Option<Self> {
        (low.attr_type() == high.attr_type()).then_some(Self { low, high })
    }

    /// The lower bound, included.
    pub fn low(&self) -> &AnnotVal {
        &self.low
    }

    /// The upper bound, included.
    pub fn high(&self) -> &AnnotVal {
        &self.high
    }
}

/// A whole query string: the [`Query`] that selects entities, and the order to
/// return them in — `<query> [ORDER BY …]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub filter: Query,
    /// Absent, matches come in the store's own order.
    pub order: Option<OrderBy>,
}

/// `ORDER BY key:attr_type [ASC | DESC]`: by one attribute, read as one
/// type.
///
/// An entity without the attribute, or holding another type there, has no
/// value to sort by: it sorts below every value, so first ascending and last
/// descending. Entities that tie come in the store's own order, in either
/// direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderBy {
    pub key: AnnotKey,
    pub attr_type: AttributeType,
    pub direction: Direction,
}

/// Which way an [`OrderBy`] runs. `ASC` when the query names neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    #[default]
    Ascending,
    Descending,
}
