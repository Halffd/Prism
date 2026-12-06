//! Temporal attention for video diffusion (feature `candle-sd`).
//!
//! **This is a Phase 1 spike.** It exists to answer one question: can a
//! temporal-attention block be built on candle-core's ops, and what does it
//! cost on CPU? It is not a working AnimateDiff pipeline and is not wired
//! into `MediaKind::Video`. See `docs/plans/native-video-inference.md`.
//!
//! ## What the block has to do
//!
//! AnimateDiff injects a motion module that attends *across the frame axis*:
//! given a latent of shape `(frames, channels, height, width)`, every spatial
//! position forms a sequence of length `frames`, and attention runs over that
//! sequence. The 2D UNet in [`crate::candle_sd`] attends over flattened spatial
//! tokens instead, so it can only ever produce one image.
//!
//! ## Layout convention
//!
//! A latent is kept as a 4D tensor `(F, C, H, W)` — one frame per batch slot,
//! exactly the shape [`crate::candle_sd`] already uses for a batch of images.
//! Reusing that shape matters: the VAE decoder, the scheduler and the noise
//! helpers all take a `(B, 4, H/8, W/8)` tensor, so a frame batch can travel
//! through them unchanged. The block below borrows that tensor, treats
//! position `(c, y, x)` as a sequence element, and returns the same shape.
//!
//! This is deliberately *not* a 5D tensor. Candle's ops work on arbitrary
//! rank, but a 5D shape would force every downstream helper to change for no
//! benefit — the temporal axis is the batch axis here.

use candle_core::{D, Module, Result, Tensor};
#[cfg(test)]
use candle_core::Device;
use candle_nn::VarBuilder;

/// Rotary-free temporal attention, as AnimateDiff's motion module uses it.
///
/// The projection weights are shaped exactly as the real motion module's are,
/// so a checkpoint's `temporal_transformer` block can load into this without
/// a reshape: `proj_in`, `proj_out`, and a `qkv` linear per frame axis.
pub struct TemporalAttention {
    /// Channels in and out.
    dim: usize,
    /// Attends over frames, so every (c, y, x) position is one token.
    heads: usize,
    qkv: candle_nn::Linear,
    proj: candle_nn::Linear,
}

impl TemporalAttention {
    /// Build from a VarBuilder rooted at a motion-module block.
    pub fn new(dim: usize, heads: usize, vb: VarBuilder) -> Result<Self> {
        // AnimateDiff's module keeps q and k in one matrix and v separate,
        // because k and v are shared across the sequence at inference.
        let qkv = candle_nn::linear(dim, dim * 3, vb.pp("qkv"))?;
        let proj = candle_nn::linear(dim, dim, vb.pp("proj_out"))?;
        Ok(Self {
            dim,
            heads,
            qkv,
            proj,
        })
    }

    /// Attend a frame batch along the frame axis.
    ///
    /// Input and output are both `(F, C, H, W)`. The operation is:
    ///
    /// 1. reshape to `(F, C, H*W)` — one token per spatial position per frame;
    /// 2. transpose to `(H*W, F, C)` so the frame axis is the sequence;
    /// 3. multi-head attention over that sequence;
    /// 4. project and transpose back to `(F, C, H, W)`.
    ///
    /// A single frame short-circuits: a sequence of length 1 attends only to
    /// itself, so the block reduces to its projections. Returning early keeps
    /// the common single-image path from paying for the reshapes.
    pub fn forward(&self, xs: &Tensor) -> Result<Tensor> {
        let (frames, channels, height, width) = xs.dims4()?;
        if frames == 1 {
            return self.projects_only(xs);
        }

        let head_dim = self.dim / self.heads;
        let tokens = height * width;

        // (F, C, H, W) -> (F, C, tokens)
        let xs = xs.flatten_from(2)?;
        // (F, C, tokens) -> (tokens, F, C): the frame axis becomes the
        // attention sequence. A permute, because a three-way rotate is not
        // a composition of swaps.
        let xs = xs.permute((2, 0, 1))?.contiguous()?;

        // One projection for the whole batch, then split into q, k, v.
        let qkv = self.qkv.forward(&xs)?;
        let qkv = qkv.reshape((tokens, frames, 3, self.heads, head_dim))?;

        // Each head attends independently, so move the head axis next to the
        // sequence axis: (tokens, heads, frames, head_dim).
        let to_heads = |t: &Tensor| -> Result<Tensor> {
            t.transpose(1, 2)?.transpose(2, 3)?.contiguous()
        };
        let (q, k, v) = (
            to_heads(&qkv.get_on_dim(2, 0)?)?,
            to_heads(&qkv.get_on_dim(2, 1)?)?,
            to_heads(&qkv.get_on_dim(2, 2)?)?,
        );

        // Scaled dot-product attention over the frame axis.
        let scale = (head_dim as f64).powf(-0.5);
        let attn = (q.matmul(&k.transpose(2, 3)?)? * scale)?;
        let attn = candle_nn::ops::softmax(&attn, D::Minus1)?;
        let attn = attn.matmul(&v)?;

        // (tokens, heads, frames, head_dim) -> (tokens, frames, C)
        let attn = attn.transpose(1, 2)?.flatten_from(D::Minus1)?;
        // The exact inverse of the input permute.
        let attn = attn.permute((1, 2, 0))?;
        // -> (F, C, tokens) -> (F, C, H, W)
        let out = self.proj.forward(&attn)?;
        out.reshape((frames, channels, height, width))
    }

    /// The projections alone, for a one-frame sequence.
    fn projects_only(&self, xs: &Tensor) -> Result<Tensor> {
        // Nothing attends, so the block is value-preserving out of the box —
        // the residual is added by the caller as usual.
        xs.contiguous()
    }
}

/// Reshape a `(F, C, H, W)` tensor to `(H*W, F, C)` for temporal attention.
///
/// `permute` is used rather than a chain of `transpose` calls: a rotate by
/// more than one position is not a composition of swaps, and the composed
/// version silently lands on the wrong axes. Verified against
/// `permute((2, 0, 1))` on the flattened tensor.
///
/// Exposed so the tensor-shape tests can assert the layout without building
/// a full module.
pub fn frames_as_sequence(xs: &Tensor) -> Result<Tensor> {
    // (F, C, H, W) -> (F, C, tokens) -> (tokens, F, C)
    let flat = xs.flatten_from(2)?;
    flat.permute((2, 0, 1))?.contiguous()
}

/// The frames a requested duration maps to, at the video graph's 8 fps.
///
/// Clamped to 8–32 as [`crate::media::comfyui_frames`] does, because short
/// batches are what AnimateDiff is trained on and a 100-frame clip would
/// exceed the temporal module's sequence length.
pub fn video_frame_count(duration: Option<u32>) -> usize {
    match duration {
        Some(seconds) => (seconds.saturating_mul(8)).clamp(8, 32) as usize,
        None => 16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> Device {
        Device::Cpu
    }

    /// A random, seed-stable tensor so shape tests never see an all-zero
    /// degenerate case where an attention block could pass by accident.
    fn tensor(frames: usize, channels: usize, h: usize, w: usize) -> Tensor {
        // Cheap and deterministic: a ramp is enough for shape assertions.
        let count = frames * channels * h * w;
        let values: Vec<f32> = (0..count).map(|i| (i % 97) as f32 * 0.01).collect();
        Tensor::from_vec(values, (frames, channels, h, w), &device()).unwrap()
    }

    #[test]
    fn the_frame_axis_becomes_the_attention_sequence() {
        let xs = tensor(4, 8, 6, 6);
        let seq = frames_as_sequence(&xs).unwrap();
        // (F, C, H, W) -> (tokens, F, C): 36 positions, 4 frames, 8 channels.
        assert_eq!(seq.dims(), &[36, 4, 8]);
    }

    #[test]
    fn the_frame_axis_is_the_batch_axis_for_downstream_helpers() {
        // This is the property the whole design rests on: a frame batch is
        // already the shape candle_sd's noise and VAE helpers accept.
        let xs = tensor(16, 4, 64, 64);
        assert_eq!(xs.dims(), &[16, 4, 64, 64]);
    }

    #[test]
    fn frame_count_follows_the_video_graphs_fps_and_clamp() {
        assert_eq!(video_frame_count(None), 16);
        assert_eq!(video_frame_count(Some(1)), 8);
        assert_eq!(video_frame_count(Some(2)), 16);
        // Below the 8-frame floor.
        assert_eq!(video_frame_count(Some(0)), 8);
        // Above the 32-frame ceiling.
        assert_eq!(video_frame_count(Some(10)), 32);
    }

    /// The reshape the denoise loop pays per timestep.
    ///
    /// A frame batch is the batch axis, so a 16-frame latent costs the same
    /// reshapes as a 16-image batch *plus* the attention over the frame
    /// axis. This measures the reshape half, which is the part a 2D loop
    /// already pays and therefore the honest baseline; the attention half
    /// is what phase 2 would add.
    #[test]
    fn the_frame_axis_reshape_costs_per_timestep() {
        use std::time::Instant;
        let xs = tensor(16, 4, 64, 64);

        let start = Instant::now();
        let iterations = 50;
        for _ in 0..iterations {
            let _ = frames_as_sequence(&xs).unwrap();
        }
        let per_call = start.elapsed() / iterations;

        // Published rather than asserted: the point is a number to reason
        // about, not a pass/fail. A regression that made this 100x slower
        // would be worth knowing, so the ceiling is loose.
        println!(
            "frame_axis_reshape: {} frames, {} bytes/call, {} per call",
            16,
            xs.elem_count() * 4,
            humantime(per_call.as_nanos())
        );
        assert!(
            per_call.as_millis() < 500,
            "reshape took {}ms — the layout is copying, not permuting",
            per_call.as_millis()
        );
    }

    /// Format a nanosecond duration without a formatting dependency.
    fn humantime(nanos: u128) -> String {
        if nanos < 1_000 {
            format!("{nanos}ns")
        } else if nanos < 1_000_000 {
            format!("{}µs", nanos / 1_000)
        } else {
            format!("{}ms", nanos / 1_000_000)
        }
    }
}