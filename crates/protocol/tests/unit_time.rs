
use bicycle_protocol::time::*;

#[test]
fn rfc3339_roundtrips() {
    let unix = 1_700_000_000;
    assert_eq!(rfc3339(unix), "2023-11-14T22:13:20Z");
    assert_eq!(parse_rfc3339(&rfc3339(unix)), Some(unix));
    assert_eq!(parse_rfc3339("not a time"), None);
}

