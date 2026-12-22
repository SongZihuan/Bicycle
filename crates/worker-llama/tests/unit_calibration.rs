//! Unit tests extracted from `src/` module `calibration`.
//! Source module: `calibration`

use bicycle_llama_sys;
use bicycle_worker_llama::calibration::Measurement;
use bicycle_worker_llama::calibration::candidates;
use bicycle_worker_llama::calibration::pick_batch;
use bicycle_worker_llama::calibration::pick_decode;
use bicycle_worker_llama::calibration::rate;
use bicycle_worker_llama::calibration::thread_candidates;

fn measurement(threads: i32, batch: i32, decode: f64, prefill: f64) -> Measurement {
    Measurement {
        threads,
        batch,
        decode_tps: decode,
        prefill_tps: prefill,
    }
}

#[test]
fn candidates_include_the_current_value_and_stay_in_range() {
    let values = candidates(thread_candidates(8, 4), 2);
    assert_eq!(values, vec![2, 3, 4, 5, 7, 8]);
    assert!(values.iter().all(|n| (1..=8).contains(n)));
}

#[test]
fn decode_keeps_the_baseline_without_a_meaningful_gain() {
    let values = [measurement(4, 7, 10.0, 50.0), measurement(5, 7, 10.2, 50.0)];
    assert_eq!(pick_decode(&values, 4).expect("baseline").threads, 4);
}

#[test]
fn decode_takes_a_clear_improvement() {
    let values = [measurement(4, 7, 10.0, 50.0), measurement(5, 7, 11.0, 50.0)];
    assert_eq!(pick_decode(&values, 4).expect("improved").threads, 5);
}

#[test]
fn batch_chooses_by_prefill_speed() {
    let values = [measurement(4, 7, 11.0, 50.0), measurement(4, 6, 10.0, 60.0)];
    assert_eq!(pick_batch(&values, 7).expect("improved").batch, 6);
}

#[test]
fn zero_timings_do_not_divide_by_zero() {
    assert_eq!(rate(8, 0.0), 0.0);
    assert_eq!(rate(8, 2.0), 4.0);
}
