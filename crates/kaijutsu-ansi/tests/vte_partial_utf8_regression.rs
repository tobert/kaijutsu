//! Regression test for a chunking bug in `vte` 0.15.0 (`Parser::advance_partial_utf8`):
//! when an incomplete multi-byte UTF-8 lead byte ends one `feed` call and the
//! next chunk completes the codepoint immediately followed by ESC (`0x1B`), `vte`
//! validates up to 3 continuation bytes together, sees ESC as valid 1-byte UTF-8,
//! and consumes past the ESC without dispatching it.
//!
//! Tracked in `docs/issues.md`. Flip the `assert_ne!` to `assert_eq!` when a
//! `vte` upgrade fixes this.

use kaijutsu_ansi::{StripParser, strip};

#[test]
fn known_bug_vte_015_drops_esc_after_chunked_partial_utf8() {
    let data: [u8; 4] = [0xCD, 0xAE, 0x1B, 0xFF];

    let one_shot = strip(&data);
    assert_eq!(
        one_shot.0, "\u{36E}",
        "one-shot behavior changed \u{2014} re-derive this test's expectations"
    );
    assert!(one_shot.1.is_empty());

    let mut parser = StripParser::new();
    parser.feed(&data[..1]);
    parser.feed(&data[1..]);
    let chunked = parser.finish();

    assert_ne!(
        chunked, one_shot,
        "vte's partial-UTF-8 chunking bug appears to be fixed upstream; \
         update this test (and docs/issues.md) to assert equality instead"
    );
    assert_eq!(chunked.0, "\u{36E}\u{FFFD}");

    // Byte-at-a-time chunking does not trigger it (only 1 byte copied per call).
    let mut byte_at_a_time = StripParser::new();
    for b in &data {
        byte_at_a_time.feed(std::slice::from_ref(b));
    }
    assert_eq!(byte_at_a_time.finish(), one_shot);
}
