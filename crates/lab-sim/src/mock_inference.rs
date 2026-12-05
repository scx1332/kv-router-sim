//! # Mock inference: how long the "GPU" takes
//!
//! Nothing in routerlab runs a model. A worker's engine loop asks a
//! [`PerfModel`] how long each piece of GPU work would take and simply
//! advances the simulated clock by that much. This file is the place to tweak
//! if you want different hardware behaviour.
//!
//! The three kinds of work an LLM inference engine does:
//!
//! * **Encode** (VLMs only): run the vision encoder over images to turn them
//!   into embedding "tokens" the language model can read.
//! * **Prefill**: one big parallel forward pass over the prompt, producing its
//!   KV cache. Compute-bound, so its cost is proportional to the number of
//!   *new* prompt tokens (tokens served from the prefix cache cost nothing).
//! * **Decode**: generate one token per running sequence per step.
//!   Memory-bandwidth-bound: the weights must be streamed from VRAM once per
//!   step whatever the batch size, so batching more sequences into a step is
//!   almost free -- each extra sequence only adds `decode_batch_slope` of the
//!   single-sequence step time. That is why continuous batching exists.
//!
//! Modern engines (vLLM, SGLang, TensorRT-LLM) run prefill chunks and decode
//! tokens *in the same step* ("chunked prefill"), so a step's duration is the
//! sum of both parts plus a fixed scheduling overhead.

use lab_types::{EngineConfig, GpuSpec, ModelSpec};

/// The swappable timing model behind every simulated GPU.
pub trait PerfModel: Send {
    /// Microseconds to vision-encode `images` images (encode workers, or a
    /// prefill worker encoding inline).
    fn encode_us(&self, gpu: &GpuSpec, model: &ModelSpec, images: u32) -> u64;

    /// Microseconds for one engine step that prefills `prefill_tokens` prompt
    /// tokens and decodes one token for each of `decode_seqs` sequences.
    fn step_us(
        &self,
        gpu: &GpuSpec,
        model: &ModelSpec,
        engine: &EngineConfig,
        prefill_tokens: u32,
        decode_seqs: u32,
    ) -> u64;
}

/// The default model: every cost is linear in the work (ARCHITECTURE §4.2).
///
/// ```text
/// encode_us  = images * 1e6 / gpu.encode_ips
/// prefill_us = prefill_tokens * 1e6 * s / gpu.prefill_tps          (s = model.compute_scale)
/// decode_us  = 0                                                    if decode_seqs == 0
///            = 1e6 * s / gpu.decode_tps * (1 + gpu.decode_batch_slope * (decode_seqs - 1))
/// step_us    = engine.step_overhead_us + prefill_us + decode_us
/// ```
///
/// Results are rounded to the nearest microsecond.
#[derive(Debug, Clone, Copy, Default)]
pub struct LinearPerfModel;

impl LinearPerfModel {
    /// The prefill part of a step, unrounded.
    pub fn prefill_us(gpu: &GpuSpec, model: &ModelSpec, prefill_tokens: u32) -> f64 {
        prefill_tokens as f64 * 1e6 * model.compute_scale / gpu.prefill_tps
    }

    /// The decode part of a step, unrounded.
    pub fn decode_us(gpu: &GpuSpec, model: &ModelSpec, decode_seqs: u32) -> f64 {
        if decode_seqs == 0 {
            return 0.0;
        }
        let single = 1e6 * model.compute_scale / gpu.decode_tps;
        single * (1.0 + gpu.decode_batch_slope * (decode_seqs - 1) as f64)
    }
}

impl PerfModel for LinearPerfModel {
    fn encode_us(&self, gpu: &GpuSpec, _model: &ModelSpec, images: u32) -> u64 {
        // The vision tower is small compared to the LLM and does not scale
        // with `compute_scale`; `encode_ips` is measured for it directly.
        (images as f64 * 1e6 / gpu.encode_ips).round() as u64
    }

    fn step_us(
        &self,
        gpu: &GpuSpec,
        model: &ModelSpec,
        engine: &EngineConfig,
        prefill_tokens: u32,
        decode_seqs: u32,
    ) -> u64 {
        let work = Self::prefill_us(gpu, model, prefill_tokens) + Self::decode_us(gpu, model, decode_seqs);
        engine.step_overhead_us + work.round() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_types::builtin_gpu_catalog;

    fn model(scale: f64) -> ModelSpec {
        ModelSpec {
            name: "m".into(),
            weights_gb: 5.0,
            kv_bytes_per_token: 131072,
            compute_scale: scale,
            max_context_tokens: 8192,
            vision: None,
        }
    }

    #[test]
    fn formulas() {
        let gpu = builtin_gpu_catalog().into_iter().find(|g| g.name == "rtx-4090").unwrap();
        let eng = EngineConfig::default();
        let p = LinearPerfModel;
        // 1000 prompt tokens at 10k tok/s = 100 ms, + 500 us overhead.
        assert_eq!(p.step_us(&gpu, &model(1.0), &eng, 1000, 0), 100_500);
        // Twice the compute = twice the time.
        assert_eq!(p.step_us(&gpu, &model(2.0), &eng, 1000, 0), 200_500);
        // One decode seq at 110 tok/s = 9091 us; 11 seqs = * (1 + 0.03*10).
        assert_eq!(p.step_us(&gpu, &model(1.0), &eng, 0, 1), 500 + 9091);
        assert_eq!(p.step_us(&gpu, &model(1.0), &eng, 0, 11), 500 + (1e6 / 110.0 * 1.3f64).round() as u64);
        // Empty step = overhead only.
        assert_eq!(p.step_us(&gpu, &model(1.0), &eng, 0, 0), 500);
        assert_eq!(p.encode_us(&gpu, &model(1.0), 4), 50_000);
    }
}
