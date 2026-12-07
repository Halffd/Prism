# TODO: Native Video Inference

**Parent plan:** `docs/plans/native-video-inference.md`
**Architecture:** `docs/local/native-video.md`
**Numbers:** `docs/local/bench.md`

Phase 1 is complete. This is the remaining work, in order, with the go/no-go
that guards each step.

## Phase 2 — settle the attention block

The one thing blocking everything else. The block compiles; its axis order
does not resolve.

- [ ] Print `qkv.dims()` after the reshape and `q.dims()` after the
      `to_heads` permutation, in one build.
- [ ] Write both `permute` calls against the observed layout.
- [ ] Remove the `#[ignore]` on `the_frame_axis_attention_costs_per_timestep`.
- [ ] Assert the output shape equals the input shape: the block must return
      `(F, C, H, W)` for that input, which is the invariant the rest of the
      design rests on.
- [ ] **Then** take the attention cost measurement the test was written for,
      as a ratio against the reshape baseline.

**Go/no-go:** a ratio under ~50x keeps the temporal module from dominating. If
it is far above that, the CPU path is not viable for a 16-frame clip and the
plan needs a device strategy before more code.

## Phase 3 — real motion-module load

- [ ] Load an actual AnimateDiff checkpoint into `TemporalAttention` through
      a `VarBuilder`.
- [ ] Confirm the `qkv` / `proj_out` weight names match the checkpoint exactly.
      The struct is shaped for this, but it is asserted by construction only.
- [ ] Verify the block's `heads` against what the checkpoint's config says.

**Go/no-go:** if the names differ, the struct changes — better to know now
than after the denoise loop is built on it.

## Phase 4 — the denoise loop

- [ ] Extend the loop in `candle_sd::render` to sample a
      `(frames, 4, h/8, w/8)` latent with frame-axis context.
- [ ] Preserve CFG batching (the double-concat of latents).
- [ ] Keep the scheduler and noise helpers unchanged — that is the point of
      keeping the frame axis as the batch axis.

## Phase 5 — decode and encode

**Open go/no-go, not yet investigated.** No H.264/MP4 encoder exists in the
tree. Before writing the loop, resolve this:

- [ ] Decide the encoder: an `openh264`-style crate, a raw annex-B writer, or
      something else.
- [ ] Confirm the licence is compatible with this project.
- [ ] Per-frame VAE decode exists and is reusable; the container is not.

If the encoder turns out to be a licensing problem, this is where the
architecture conversation reopens — a raw NV12/WEBM path is possible and
avoids H.264 entirely.

## Phase 6 — surface

- [ ] `candle_video::run(MediaKind::Video, req)` with a native provider id.
- [ ] Register it in `providers_json` **alongside** `comfyui`, not replacing it.
- [ ] Extend `media.rs`'s video provider list.
- [ ] Parity test: both backends answer the same `MediaRequest` shape.

## Phase 7 — docs and cleanup

- [ ] Update `docs/TODO.md` to record that ComfyUI is optional, not required.
- [ ] Replace the `native-video.md` "not verified" list with what phase 2–6
      settled.
- [ ] Re-measure the bench numbers on a quiet box and correct `bench.md`.

## Phase 0 — done: the optional Python sidecar

The "both" decision: native Rust stays the target, and a Prism-owned diffusers
sidecar ships as an *optional external backend* so nothing is blocked.

- [x] `SIDECAR_ID` in `media.rs`, its default port (8190, distinct from
      ComfyUI's 8188 and A1111's 7860), and `is_async_provider` entry.
- [x] `sidecar_video_body` — diffusers-side naming, `frames` clamped by the
      same `comfyui_frames` the ComfyUI graph uses, optional fields omitted
      rather than sent empty.
- [x] Poll route `/v1/video/{id}`; the generic status/media tail reads it, so
      no bespoke poll code.
- [x] The media panel offers `sidecar` for video-gen.
- [x] A refused connection names the fix (`prism sidecar`) instead of a bare
      fetch error — and only for the sidecar, not for a remote provider.

**Still to do:** the sidecar *process* itself. The Rust side speaks its HTTP
contract; nothing spawns or supervises the Python daemon. That is the
`prism sidecar` command the error message already points at, and it needs the
bundling decision (wheel, uv, or venv-per-install) resolved before it exists.

## Explicitly out of scope

- Making the sidecar the default. It is an alternative path, not the answer.
- A device strategy (Metal/CUDA) for the native path — not needed until phase
  2 says the CPU path is too slow.
- Android. The size rules it out before speed does.