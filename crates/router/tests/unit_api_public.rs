//! Unit tests extracted from `src/` module `api::public`.
//! Source module: `api::public`

use bicycle_router::api::public::*;

#[test]
fn parses_closed_range() {
    assert_eq!(
        parse_range("bytes=0-99", 1000).unwrap(),
        ByteRange { start: 0, end: 99 }
    );
    assert_eq!(parse_range("bytes=10-19", 1000).unwrap().len(), 10);
}

#[test]
fn parses_open_ended_range() {
    assert_eq!(
        parse_range("bytes=990-", 1000).unwrap(),
        ByteRange {
            start: 990,
            end: 999
        }
    );
}

#[test]
fn parses_suffix_range() {
    assert_eq!(
        parse_range("bytes=-100", 1000).unwrap(),
        ByteRange {
            start: 900,
            end: 999
        }
    );
    assert_eq!(
        parse_range("bytes=-5000", 1000).unwrap(),
        ByteRange { start: 0, end: 999 }
    );
}

#[test]
fn clamps_end_to_file_length() {
    assert_eq!(
        parse_range("bytes=0-999999", 1000).unwrap(),
        ByteRange { start: 0, end: 999 }
    );
}

#[test]
fn rejects_bad_ranges() {
    assert_eq!(parse_range("items=0-1", 1000), Err(RangeError::Malformed));
    assert_eq!(
        parse_range("bytes=0-1,5-6", 1000),
        Err(RangeError::MultipleRanges)
    );
    assert_eq!(
        parse_range("bytes=1000-", 1000),
        Err(RangeError::Unsatisfiable)
    );
    assert_eq!(
        parse_range("bytes=5-4", 1000),
        Err(RangeError::Unsatisfiable)
    );
    assert_eq!(parse_range("bytes=-", 1000), Err(RangeError::Malformed));
    assert_eq!(parse_range("bytes=0-1", 0), Err(RangeError::Unsatisfiable));
}
