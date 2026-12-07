# Benchmarks: Native Video Inference

**Status:** partial — the reshape is measured, the attention is not
**Method:** `cargo test -p prism-core --features candle-sd --lib candle_video -- --nocapture`
**Environment:** see below; the numbers move a lot with load

## Layout cost — measured

Three runs of the same command, same source, same binary, minutes apart. All
for a `(16, 4, 64, 64)` latent — 16 frames, 4 channels, 512×512 pixels,
1,048,576 floats (4 MB).

| Run | permute (a view) | contiguous (a copy) | ratio | conditions |
|---|---|---|---|---|
| A | 2 µs | 321 ms | ~160,000× | quiet box, load low |
| B | 452 µs | 657 ms | ~1,450× | load 20–25, 1.4 GiB free |
| C | 147 µs | 586 ms | ~4,000× | load 20.6, same as B |

The two numbers are the same operation, differing by one call:

- `permute` returns a **view**. No bytes move. Candle records the new stride.
- `contiguous` **materialises** 4 MB into a compact buffer.

**Read the ratio, not the absolute values.** The absolute numbers span three
orders of magnitude across runs on the same box, so none of them is a number
to design against. Even the ratio carries a factor of a few. What is stable
is the *shape* of the result: a view is three to five orders of magnitude
cheaper than a copy, and copy cost tracks memory bandwidth, which is what the
load figures move.

### What this means

A projection reads its input, so a production path pays the copy once per
timestep and cannot avoid it. At the worst measured rate (~0.6 s per call),
~20 timesteps is ~12 seconds of layout overhead for one 16-frame latent at
512×512 — not the bottleneck, but not free either, and worth re-measuring
quietly before anyone treats it as negligible.

`unet_2d` in 2D pays the same reshape for a 16-image batch, so this is not a
regression against what already works; it is the cost the 2D path already has.

## Attention cost — NOT measured

The test exists (`the_frame_axis_attention_costs_per_timestep`), and it is
`#[ignore]`d because `TemporalAttention::forward` does not run. Once phase 2
fixes the axis order, it publishes:

```
frame_axis_attention: <frames> frames, <dim> dim, <per call> (<ratio>x the reshape)
extrapolated: <per call> per timestep x 20 steps = <total> per 16-frame latent
```

**This is the number that decides whether the native path is viable on CPU.**

### Extrapolation caveat

The extrapolation assumes 20 timesteps and a linear cost. Both are rough: the
scheduler's step count varies, and attention does not scale linearly in the
frame count (it is quadratic in the sequence length, i.e. the frame count).
Treat the extrapolation as an upper-bound shape, not a measurement.

## Not yet benchmarked at all

- The UNet3D forward. It does not exist; this is phase 2's other number.
- Per-frame VAE decode. Exists and is reused, but never measured over a
  frame batch.
- AnimateDiff motion-module inference specifically.

## Reproducing

```bash
cd /host/Prism
cargo test -p prism-core --features candle-sd --lib candle_video -- --nocapture
```

Run it **twice, on a quiet box, and report both**. The first pair of numbers
above was 2 µs / 321 ms; a later pair on the same source was 452 µs / 657 ms.
A single measurement on a loaded machine is not a number worth writing down.

The compile is also slow here: ~20 minutes per iteration at load 20–25, and
one iteration was OOM-killed (exit 137) in a way that left a stale binary
producing a plausible but false error.