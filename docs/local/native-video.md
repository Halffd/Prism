# Local Video Generation: Architecture

**Status:** sidecar protocol landed; the daemon's lifecycle is not built
**Crate:** `crates/prism-core`, feature `candle-sd`
**Plan:** `docs/plans/native-video-inference.md`
**Roadmap:** `docs/local/TODO-native-video.md`

## The principle this architecture is built on

**Prism owns the user experience, lifecycle, configuration, model management
and provider abstraction. The inference implementation can be Rust, Python, or
an external backend.**

That framing matters more than any single backend, and it replaces an earlier
and wrong one: that native Rust inference is the "principled" answer and
Python a compromise. It isn't. If the model ecosystem is Python-first, a
well-contained Python sidecar is the better *implementation* — what matters is
that Prism owns the lifecycle, so the engine is replaceable without rewriting
the product.

## The problem this solves

Local video generation currently requires a separately installed and
manually configured ComfyUI instance. ComfyUI is not the video model — it is an
execution environment for Stable Diffusion graphs. Requiring users to install
and configure a second AI application per capability makes Prism a collection
of configuration panels rather than the application.

## The shape

```
Prism
  ├── sidecar     8190  Prism-owned Python daemon (AnimateDiff)
  ├── comfyui     8188  external workflow engine (advanced users)
  ├── a1111       7860  external image backend
  └── cloud             runway, kling, luma, …
```

Three of these are external installs the user manages. The sidecar is the one
Prism spawns, watches, and stops — which is why its not-running state is a
first-class message rather than an opaque transport error.

## Decisions the lifecycle must honour

These are settled before the daemon exists, because retrofitting any of them
means rewriting the supervisor.

**1. The sidecar is not a service.** It starts lazily on the first video
request, is reused while needed, and stops on an explicit idle policy. A
permanently-running Python process for a capability the user touches
occasionally is the "collection of daemons" problem wearing a different hat.

**2. Prism does not bind to a Python environment strategy.** `uv` managing an
isolated per-install environment with a lockfile is the leaning, because it
gives reproducibility without touching the system Python. The abstraction must
not make this a one-way door.

**3. The HTTP protocol is independent of the process manager.** The core talks
to a sidecar that is already running exactly as it talks to one it spawned.
That keeps remote/local symmetric, and it is what makes the whole surface
testable without launching Python.

**Security, non-negotiable.** The daemon binds loopback by default, local
requests carry a per-instance token, and an open localhost port is never
treated as trusted. The token is generated per install, not a constant.

## What already exists (verified, not inferred)

| Layer | Location | State |
|---|---|---|
| Candle SD | `crates/prism-core/src/candle_sd.rs` (629 lines) | Real inference. Loads `unet_2d::UNet2DConditionModel`; `render()` is txt2img only |
| Candle LLM | `crates/prism-core/src/candle_llm.rs` (1196 lines) | Real inference: CLIP/tokenizer/VAE/scheduler |
| Native SD | `crates/prism-core/src/native_sd.rs` (520 lines) | Deterministic preview; `run()` returns "images only" for anything else |
| Video graph | `crates/prism-core/src/media.rs` | Builds the AnimateDiff graph as JSON (`comfyui_animatediff_workflow`), clamps frames at 8 fps |
| Video transport | `libs/video-gen/src/index.ts` (394 lines) | ~50 lines of HTTP: queue, poll history, fetch output |

The denoise loop in `candle_sd.rs::render` works on a 4D
`(batch, 4, h/8, w/8)` latent and calls `unet.forward` per timestep with CFG
batching. There is no frame axis anywhere in it.

## The gap

AnimateDiff injects temporal-attention motion modules into a frozen SD UNet.
Sampling therefore happens over a `(frames, 4, h/8, w/8)` latent with attention
across the frame axis. That needs a **UNet3D**, which candle-transformers 0.11
does not ship.

**Verified against the crate's full module list** (docs.rs, 0.11.1): there is no
UNet3D and no temporal/video model. `stable_diffusion` and `wuerstchen` are the
only diffusion families. Every other module is LLM, vision, or audio. So step 3
of the plan is "implement", never "adopt".

An H.264 encode step is also absent. ComfyUI's VideoHelperSuite node does that
work today; no MP4 container or encoder dependency exists in the tree. This is
a second go/no-go, still open.

## The layout: the part phase 1 settled

A latent is kept as a 4D tensor `(F, C, H, W)` — one frame per batch slot,
exactly the shape candle_sd uses for a batch of images.

This is the whole reason the design is cheap: a frame batch *is* the batch
axis, so the VAE decoder, the scheduler, and the noise helpers all take a
`(B, 4, H/8, W/8)` tensor and pass a frame batch through unchanged. No 5D
tensor, no changes downstream.

The temporal block borrows that tensor, treats position `(c, y, x)` as a
sequence element, and returns the same shape.

### The one rule worth remembering

**A rotate of more than one axis is not a composition of swaps.**

`transpose(0,2)` then `transpose(0,1)` looks correct and lands on the wrong
axes. `permute((2, 0, 1))` is the operation that actually does it. A test
asserting the *layout* caught this — a test asserting only outputs would not
have.

Two related traps, both hit in this module:

- `flatten_from(D::Minus1)` on a 4D tensor flattens only the last axis and
  leaves the rank unchanged, so a following 3D permute fails on a tensor it
  expected to be 3D. `flatten_from(2)` is what merges two axes.
- A second `transpose` acts on the already-permuted tensor, so its axis index
  means something different than the first call intended.

## What is verified and what is not

**Verified**

- The layout: `frames_as_sequence` maps `(F, C, H, W)` → `(H*W, F, C)` correctly,
  asserted by a tensor-shape test.
- A frame batch is accepted unchanged by the 2D pipeline's shape conventions.
- Frame count clamps at 8 fps, 8–32, matching `media::comfyui_frames`.
- The reshape cost (see `bench.md`).

**Not verified**

- The attention `forward`'s correctness. Its q/k/v axis order is unsettled; the
  test is `#[ignore]` with the diagnostic to run. Nothing wires this block to
  `MediaKind::Video`.
- No motion-module checkpoint has been loaded, so the weight shapes are asserted
  by construction and by the docs, not by a real load.
- The 3D attention cost is unmeasured — that is phase 2's first number.

## The successor's first move

One build, two `eprintln!`, then fix:

1. In `TemporalAttention::forward`, print `qkv.dims()` after the
   `reshape((tokens, frames, 3, heads, head_dim))`.
2. Print `q.dims()` after the `to_heads` permutation of one of q, k, v.
3. Write the two `permute` calls against those observed numbers, delete the
   `#[ignore]`, and re-run.

Do not iterate by compilation. Four compile-guess cycles cost roughly 80
minutes on this host for one unresolved axis order, and one of them was a
SIGKILL that left a stale binary producing a believable error from code that
had already changed.