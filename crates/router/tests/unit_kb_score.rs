//! Unit tests extracted from `src/` module `kb::score`.
//! Source module: `kb::score`

use bicycle_router::kb::score::blob_to_vector;
use bicycle_router::kb::score::vector_to_blob;
use bicycle_router::kb::score::*;

#[test]
fn vectors_roundtrip_and_normalize() {
    let mut vector = vec![3.0, 4.0];
    normalize(&mut vector);
    assert!((vector[0] - 0.6).abs() < 1e-6);
    assert!((vector[1] - 0.8).abs() < 1e-6);
    let blob = vector_to_blob(&vector);
    assert_eq!(blob_to_vector(&blob), vector);
}
