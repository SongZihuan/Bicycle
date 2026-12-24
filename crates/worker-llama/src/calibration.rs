//! CPU thread calibration for the llama.cpp engine.
//!
//! Runs a short, fixed workload with a few thread counts and keeps the
//! fastest. Only the CPU backend is calibrated: GPU offload is a compile-time
//! property of the build, not a per-thread runtime knob, and most phones have
//! no GPU backend at all.

use std::time::Instant;

use bicycle_llama_sys as sys;
use bicycle_worker_core::engine::EngineError;

use crate::{LlamaEngine, llama_clear, process_tokens};

/// Tokens timed for prompt processing.
const PREFILL_TOKENS: usize = 32;
/// Tokens timed one by one for decoding.
const DECODE_TOKENS: usize = 4;
/// Improvement a candidate needs before it replaces the current threads.
const MIN_GAIN: f64 = 1.05;

/// Best thread counts measured on the loaded model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThreadCalibration {
    /// Threads used for single-token decoding.
    pub n_threads: i32,
    /// Threads used for prompt processing.
    pub n_threads_batch: i32,
    /// Decode speed measured with the chosen counts.
    pub decode_tokens_per_sec: f64,
    /// Prompt speed measured with the chosen counts.
    pub prefill_tokens_per_sec: f64,
}

#[derive(Debug, Clone, Copy)]
struct Measurement {
    threads: i32,
    batch: i32,
    pub decode_tps: f64,
    pub prefill_tps: f64,
}

impl LlamaEngine {
    /// Benchmarks CPU thread counts on the loaded model and returns the
    /// fastest. The KV cache is cleared and the previous settings restored
    /// afterwards, so the next request simply re-prefills.
    ///
    /// # Errors
    /// Returns [`EngineError::NotLoaded`] without a model,
    /// [`EngineError::ContextOverflow`] when the context is too small for the
    /// benchmark, and [`EngineError::Other`] when no timing could be measured.
    pub fn calibrate_threads(&mut self) -> Result<ThreadCalibration, EngineError> {
        if self.ctx.is_null() || self.vocab.is_null() {
            return Err(EngineError::NotLoaded);
        }
        let needed = u32::try_from(PREFILL_TOKENS + DECODE_TOKENS).unwrap_or(u32::MAX);
        if self.n_ctx < needed.saturating_add(1) {
            return Err(EngineError::ContextOverflow {
                prompt_tokens: needed,
                n_ctx: self.n_ctx,
            });
        }

        // A repeated BOS is model-agnostic and costs the same as real tokens.
        // SAFETY: the vocab belongs to the loaded model.
        let token = unsafe { sys::llama_vocab_bos(self.vocab) };
        let token = if token < 0 { 0 } else { token };
        let tokens = vec![token; needed as usize];

        // SAFETY: the context is loaded and owned by this thread.
        let (original_threads, original_batch) = unsafe {
            (
                sys::llama_n_threads(self.ctx),
                sys::llama_n_threads_batch(self.ctx),
            )
        };
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let big = crate::performance_cores().unwrap_or(cores.saturating_sub(1).max(1));

        let result = self.benchmark(&tokens, cores, big, original_threads, original_batch);

        // SAFETY: same loaded context; put back exactly what the caller had.
        unsafe {
            sys::llama_set_n_threads(self.ctx, original_threads, original_batch);
            llama_clear(self.ctx);
        }
        self.forget_cache();
        result
    }

    fn benchmark(
        &mut self,
        tokens: &[sys::llama_token],
        cores: usize,
        big: usize,
        original_threads: i32,
        original_batch: i32,
    ) -> Result<ThreadCalibration, EngineError> {
        // Warm up graph allocation so the first candidate is not penalized.
        let _ = self.measure(tokens, original_threads, original_batch);

        let mut decode = Vec::new();
        for threads in candidates(thread_candidates(cores, big), original_threads) {
            if let Some((decode_tps, prefill_tps)) = self.measure(tokens, threads, original_batch) {
                decode.push(Measurement {
                    threads,
                    batch: original_batch,
                    decode_tps,
                    prefill_tps,
                });
            }
        }
        let best_decode = pick_decode(&decode, original_threads)
            .ok_or_else(|| EngineError::Other("thread calibration produced no timings".into()))?;

        let mut batch = Vec::new();
        for threads_batch in candidates(batch_candidates(cores, big), original_batch) {
            if let Some((decode_tps, prefill_tps)) =
                self.measure(tokens, best_decode.threads, threads_batch)
            {
                batch.push(Measurement {
                    threads: best_decode.threads,
                    batch: threads_batch,
                    decode_tps,
                    prefill_tps,
                });
            }
        }
        let best = pick_batch(&batch, original_batch).unwrap_or(best_decode);
        Ok(ThreadCalibration {
            n_threads: best.threads,
            n_threads_batch: best.batch,
            decode_tokens_per_sec: best.decode_tps,
            prefill_tokens_per_sec: best.prefill_tps,
        })
    }

    /// Times one prompt pass and one short decode with the given threads.
    fn measure(
        &mut self,
        tokens: &[sys::llama_token],
        n_threads: i32,
        n_threads_batch: i32,
    ) -> Option<(f64, f64)> {
        // SAFETY: the context is loaded and owned by this thread.
        unsafe {
            sys::llama_set_n_threads(self.ctx, n_threads, n_threads_batch);
            llama_clear(self.ctx);
        }
        let split = tokens.len().checked_sub(DECODE_TOKENS)?;

        let prefill_start = Instant::now();
        // SAFETY: the context is loaded and `tokens` fit in n_ctx.
        if unsafe { process_tokens(self.ctx, &tokens[..split], 0, false) }.is_err() {
            return None;
        }
        let prefill_secs = prefill_start.elapsed().as_secs_f64();

        let decode_start = Instant::now();
        for (index, &token) in tokens[split..].iter().enumerate() {
            let pos = i32::try_from(split + index).ok()?;
            // Ask for logits on the last token: real generation samples there.
            let want_logits = index + 1 == DECODE_TOKENS;
            // SAFETY: same context; positions stay below n_ctx.
            if unsafe { process_tokens(self.ctx, &[token], pos, want_logits) }.is_err() {
                return None;
            }
        }
        let decode_secs = decode_start.elapsed().as_secs_f64();

        Some((rate(DECODE_TOKENS, decode_secs), rate(split, prefill_secs)))
    }
}

fn rate(tokens: usize, secs: f64) -> f64 {
    if secs > 0.0 {
        tokens as f64 / secs
    } else {
        0.0
    }
}

/// Thread counts worth timing for decoding.
fn thread_candidates(cores: usize, big: usize) -> Vec<i32> {
    let cores = cores.max(1);
    let big = big.clamp(1, cores);
    let mut values = vec![
        big,
        big.saturating_sub(1),
        big.saturating_add(1),
        cores.saturating_sub(1),
        cores,
    ];
    values.retain(|n| *n >= 1 && *n <= cores);
    values.sort_unstable();
    values.dedup();
    values
        .into_iter()
        .filter_map(|n| i32::try_from(n).ok())
        .collect()
}

/// Thread counts worth timing for prompt processing.
fn batch_candidates(cores: usize, big: usize) -> Vec<i32> {
    let cores = cores.max(1);
    let big = big.clamp(1, cores);
    let mut values = vec![cores, cores.saturating_sub(1), big, cores / 2];
    values.retain(|n| *n >= 1 && *n <= cores);
    values.sort_unstable();
    values.dedup();
    values
        .into_iter()
        .filter_map(|n| i32::try_from(n).ok())
        .collect()
}

fn candidates(mut values: Vec<i32>, current: i32) -> Vec<i32> {
    if current >= 1 && !values.contains(&current) {
        values.push(current);
        values.sort_unstable();
    }
    values
}

fn pick_decode(candidates: &[Measurement], baseline: i32) -> Option<Measurement> {
    pick_best(
        candidates,
        baseline,
        |m| m.threads,
        |m| m.decode_tps,
        |m| m.prefill_tps,
    )
}

fn pick_batch(candidates: &[Measurement], baseline: i32) -> Option<Measurement> {
    pick_best(
        candidates,
        baseline,
        |m| m.batch,
        |m| m.prefill_tps,
        |m| m.decode_tps,
    )
}

/// Keep the baseline unless a candidate is at least [`MIN_GAIN`] faster.
fn pick_best(
    candidates: &[Measurement],
    baseline: i32,
    key: impl Fn(&Measurement) -> i32,
    primary: impl Fn(&Measurement) -> f64,
    secondary: impl Fn(&Measurement) -> f64,
) -> Option<Measurement> {
    let best = candidates.iter().copied().max_by(|a, b| {
        primary(a)
            .total_cmp(&primary(b))
            .then(secondary(a).total_cmp(&secondary(b)))
    })?;
    let baseline = candidates.iter().copied().find(|m| key(m) == baseline);
    match baseline {
        Some(base) if primary(&best) < primary(&base) * MIN_GAIN => Some(base),
        _ => Some(best),
    }
}

#[cfg(test)]
mod tests {
    use super::Measurement;
    use super::pick_batch;
    use super::pick_decode;
    use super::rate;
    use super::thread_candidates;
    use super::*;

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
}
