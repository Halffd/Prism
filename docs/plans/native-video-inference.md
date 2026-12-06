# Native Video Inference

**Status:** proposal, not started
**Description:** Native AnimateDiff inference pipeline

## Why

Local video generation currently requires a separately installed and manually
configured ComfyUI instance. ComfyUI is not the video model — it is an execution
environment for Stable Diffusion graphs. Requiring users to install and configure
a second AI application per capability makes Prism a collection of configuration
panels rather than the application.

The user chose the native path over bundling ComfyUI, explicitly accepting that it
is the more expensive option.

## Verified starting point

Read directly from the tree, not inferred:

| Layer | Location | State |
|---|---|---|
| Candle SD | `crates/prism-core/src/candle_sd.rs` (629 lines) | Real inference. Loads `unet_2d::UNet2DConditionModel`; `render()` is txt2img only |
| Candle LLM | `crates/prism-core/src/candle_llm.rs` (1196 lines) | Real inference: CLIP/tokenizer/VAE/scheduler |
| Native SD | `crates/prism-core/src/native_sd.rs` (520 lines) | Deterministic preview; `run()` returns "images only" for anything else |
| Video graph | `crates/prism-core/src/media.rs` | Builds the AnimateDiff graph as JSON (`comfyui_animatediff_workflow`), clamps frames at 8 fps |
| Video transport | `libs/video-gen/src/index.ts` (394 lines) | ~50 lines of HTTP: queue, poll history, fetch output |

The denoise loop in `candle_sd.rs::render` works on a 4D
`(batch, 4, h/8, w/8)` latent and calls `unet.forward` per timestep with CFG
batching by concatenating latents twice. There is no frame axis anywhere.

## The gap

AnimateDiff injects temporal-attention motion modules into a frozen SD UNet.
Sampling therefore happens over a `(frames, 4, h/8, w/8)` latent with attention
across the frame axis. That needs a **UNet3D**, which candle-transformers 0.11
does not appear to ship — every call site here is `UNet2DConditionModel`. This
could not be confirmed from this box because the registry sources are not on
disk. Re-verifying it is step 1 and it is a go/no-go for the whole plan.

An H.264 encode step is also absent: ComfyUI's VideoHelperSuite node does that
work today. No MP4 container or encoder dependency exists in the tree.

## Steps

1. ~~**Re-verify the 3D UNet gap**~~ — **RESOLVED, and it is a negative.**
   The full candle-transformers 0.11.1 module list (docs.rs) contains no UNet3D
   and no temporal/video model. `stable_diffusion` and `wuerstchen` are the only
   diffusion families; every other module is LLM, vision, or audio. Step 3 is
   therefore "implement", never "adopt". This is a go for the plan, but it
   confirms the most expensive reading of it.
2. **Model layout helpers** — AnimateDiff motion-module discovery, following the
   `ModelPaths::from_dir` conventions already in `candle_sd.rs`.
3. **UNet3D** — frame axis plus temporal attention, mirroring the existing
   `unet_2d` usage. Tensor-shape test.
4. **Motion modules over the frozen SD UNet** — load, inject, and drop cleanly.
5. **Denoise loop over frames** — sample `(frames, 4, h/8, w/8)` with frame-axis
   context, preserving CFG batching.
6. **Frame decode + encode** — per-frame VAE decode, then an H.264/MP4 container.
   The encoder dependency is its own go/no-go.
7. **Expose `candle_video::run`** for `MediaKind::Video` with a native provider
   id, registered in `providers_json` alongside `comfyui`.
8. **Keep ComfyUI as an external backend** — `media.rs` and `video-gen` stay
   working; a parity test proves both answer the same request shape.
9. **Tests** — tensor shapes, frame clamping (8 fps, 8–32), request-body replay.
10. **Docs** — `docs/TODO.md` records that ComfyUI is optional, not required.

## User-visible outcome

`MediaKind::Video` gains a native backend. ComfyUI remains available for advanced
custom workflows. Local video generation no longer requires installing a second
application.

## Caveats recorded up front

Video generation is computationally expensive regardless of backend. Native
inference removes the *install* burden, not the compute or model-download
requirements. AnimateDiff motion modules must still be downloaded.