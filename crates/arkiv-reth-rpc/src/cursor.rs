//! Opaque pagination cursors for `arkiv_query`.
//!
//! A cursor is base64 of three little things: the position to resume at, the
//! block its page was read at, and a **binding** — a hash of the query text,
//! that block, and the projection. Resuming with a cursor whose binding doesn't
//! match the current request is an error rather than a silently different page.
//!
//! That matters because the underlying position is just an offset. Handed a
//! bare offset, a caller could pair page 2 of one query with page 1 of another and
//! get a result set that never existed at any single moment. Binding makes that
//! combination fail loudly, and keeps the encoding opaque so nobody builds a
//! client that arithmetics on it.

use alloy_primitives::keccak256;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// The scheme marker the spec shows on a cursor.
const PREFIX: &str = "b64:";

/// Bytes of the binding hash kept. Eight is plenty to catch a mismatched
/// cursor; this is a consistency check, not a security boundary.
const BINDING_LEN: usize = 8;

/// What a cursor is tied to: this query, at this block, with this projection.
pub type Binding = [u8; BINDING_LEN];

/// Why a cursor was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorError {
    /// Not a cursor this node issued: wrong prefix, bad base64, wrong length.
    Malformed,
    /// A well-formed cursor from a *different* query, block or projection.
    Mismatched,
}

impl CursorError {
    pub const fn message(self) -> &'static str {
        match self {
            Self::Malformed => "cursor is malformed — pass back the cursor from the previous page",
            Self::Mismatched => {
                "cursor belongs to a different query, block or select — start a new page-through"
            }
        }
    }
}

/// The binding for a request. Length-prefixing the query keeps the parts from
/// running together, so two different requests cannot hash the same.
pub fn binding(query: &str, block: u64, projection_fingerprint: &[u8]) -> Binding {
    let mut preimage = Vec::with_capacity(query.len() + projection_fingerprint.len() + 24);
    preimage.extend_from_slice(b"arkiv.cursor");
    preimage.extend_from_slice(&(query.len() as u64).to_be_bytes());
    preimage.extend_from_slice(query.as_bytes());
    preimage.extend_from_slice(&block.to_be_bytes());
    preimage.extend_from_slice(projection_fingerprint);

    let digest = keccak256(preimage);
    let mut out = [0u8; BINDING_LEN];
    out.copy_from_slice(&digest[..BINDING_LEN]);
    out
}

/// A cursor as its caller sent it back, before it is checked against the
/// request it came with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    /// The block the cursor's page was read at, and so the block every later
    /// page is read at.
    pub block: u64,
    position: u64,
    binding: Binding,
}

impl Cursor {
    /// Where to resume, if this cursor was issued for a request with this
    /// binding.
    pub fn position(&self, expected: Binding) -> Result<u64, CursorError> {
        if self.binding == expected {
            Ok(self.position)
        } else {
            Err(CursorError::Mismatched)
        }
    }
}

/// Bytes of an encoded cursor: the binding, the block, the position.
const RAW_LEN: usize = BINDING_LEN + 2 * size_of::<u64>();

/// Encode a resume position for a request with this binding, read at `block`.
///
/// The block is in the binding too. It is carried in the open as well so the
/// next request need not name it: a cursor alone says which block to read.
pub fn encode(position: u64, block: u64, binding: Binding) -> String {
    let mut raw = [0u8; RAW_LEN];
    raw[..BINDING_LEN].copy_from_slice(&binding);
    raw[BINDING_LEN..BINDING_LEN + 8].copy_from_slice(&block.to_be_bytes());
    raw[BINDING_LEN + 8..].copy_from_slice(&position.to_be_bytes());
    format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(raw))
}

/// Read a cursor back. Whether it belongs to the request at hand is a second
/// question, answered by [`Cursor::position`] once the block is known.
pub fn parse(text: &str) -> Result<Cursor, CursorError> {
    let encoded = text.strip_prefix(PREFIX).ok_or(CursorError::Malformed)?;
    let raw = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| CursorError::Malformed)?;
    if raw.len() != RAW_LEN {
        return Err(CursorError::Malformed);
    }
    let word = |at: usize| -> u64 {
        u64::from_be_bytes(raw[at..at + 8].try_into().expect("checked length"))
    };
    let mut binding = [0u8; BINDING_LEN];
    binding.copy_from_slice(&raw[..BINDING_LEN]);
    Ok(Cursor {
        block: word(BINDING_LEN),
        position: word(BINDING_LEN + 8),
        binding,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FINGERPRINT: &[u8] = b"select";
    const BLOCK: u64 = 7;

    fn bound() -> Binding {
        binding("a = true", BLOCK, FINGERPRINT)
    }

    fn position(text: &str, expected: Binding) -> Result<u64, CursorError> {
        parse(text)?.position(expected)
    }

    #[test]
    fn a_cursor_round_trips_within_its_own_request() {
        let cursor = encode(42, BLOCK, bound());
        assert_eq!(position(&cursor, bound()).unwrap(), 42);
        // Including the edges.
        assert_eq!(position(&encode(0, BLOCK, bound()), bound()).unwrap(), 0);
        assert_eq!(
            position(&encode(u64::MAX, BLOCK, bound()), bound()).unwrap(),
            u64::MAX
        );
    }

    /// The next request can leave `atBlock` out: the cursor names the block.
    #[test]
    fn a_cursor_carries_the_block_its_page_was_read_at() {
        assert_eq!(parse(&encode(42, BLOCK, bound())).unwrap().block, BLOCK);
        assert_eq!(
            parse(&encode(0, u64::MAX, bound())).unwrap().block,
            u64::MAX
        );
    }

    /// The block in the open is a convenience, not what the cursor is checked
    /// by: one edited to name another block no longer matches its binding.
    #[test]
    fn a_cursor_moved_to_another_block_is_refused() {
        let moved = parse(&encode(42, BLOCK + 1, bound())).unwrap();
        let at_its_claimed_block = binding("a = true", moved.block, FINGERPRINT);
        assert_eq!(
            moved.position(at_its_claimed_block),
            Err(CursorError::Mismatched)
        );
    }

    #[test]
    fn cursors_are_opaque_and_carry_the_scheme_marker() {
        let cursor = encode(42, BLOCK, bound());
        assert!(cursor.starts_with("b64:"), "{cursor}");
        // The position is not readable in the open, so nobody can do arithmetic on it.
        assert!(!cursor.contains("42"), "{cursor}");
    }

    #[test]
    fn a_cursor_from_another_request_is_refused() {
        let cursor = encode(42, BLOCK, bound());
        for other in [
            binding("a = false", 7, FINGERPRINT),    // different query
            binding("a = true", 8, FINGERPRINT),     // different block
            binding("a = true", 7, b"other select"), // different projection
        ] {
            assert_eq!(position(&cursor, other), Err(CursorError::Mismatched));
        }
    }

    #[test]
    fn malformed_cursors_are_told_apart_from_mismatched_ones() {
        assert_eq!(position("", bound()), Err(CursorError::Malformed));
        assert_eq!(position("0x2a", bound()), Err(CursorError::Malformed));
        // The old transparent-hex form is no longer a cursor.
        assert_eq!(position("b64:!!!!", bound()), Err(CursorError::Malformed));
        for wrong_length in [4, 16, 25] {
            assert_eq!(
                position(
                    &format!("b64:{}", URL_SAFE_NO_PAD.encode(vec![0u8; wrong_length])),
                    bound()
                ),
                Err(CursorError::Malformed),
            );
        }
    }

    #[test]
    fn the_binding_separates_query_from_block_and_projection() {
        // Length-prefixing means a query that "borrows" the next field's bytes
        // still hashes differently.
        assert_ne!(binding("ab", 0, b""), binding("a", 0, b"b"));
    }
}
