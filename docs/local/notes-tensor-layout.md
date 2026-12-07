# Notes: tensor axis layout, and the loop it caused

Phase 1 of native video inference, written down while it is still fresh.

This is not documentation of a working thing. It is the record of roughly 80
minutes spent getting an axis order wrong four times, and what it cost.

## The facts worth keeping

The bugs in `candle_video.rs`'s attention block are these, each hit in turn, and
each confirmed against the actual build log rather than remembered:

1. **A rotate of more than one axis is not a composition of swaps.**
   `transpose(0,2)` then `transpose(0,1)` looks right and landed on
   `[8, 36, 4]` instead of `[36, 4, 8]`. `permute((2, 0, 1))` is the operation
   that does the job. This is the one a test caught.

2. **A second `transpose` acts on the already-permuted tensor.** Its axis index
   means something different than the first call intended. Chaining them
   inside `to_heads` produced a mis-shaped q/k/v whose failure surfaced two
   steps later as an unrelated-looking permute error.

3. **`flatten_from(D::Minus1)` on a 4D tensor flattens only the last axis and
   leaves the rank unchanged.** A following 3D permute then fails on a tensor
   it expected to be 3D. `flatten_from(2)` merges two axes.

4. **`matmul` reports errors by shape, not by meaning.** The logs show three
   distinct messages across the four cycles — `tensor [16, 64, 2, 4]`,
   `lhs: [64, 8, 16], rhs: [64, 8, 8]` and `lhs: [16, 8, 64], rhs: [16, 8, 8]`
   — and every one was arithmetically consistent with the code that produced
   it. None of them named the axis that was wrong. That is the property that
   made iterating on them worthless.

## The method error

The cost of a build+test cycle here is ~20 minutes. I used it as a probe:
change a permutation, compile, read the error, repeat.

Four cycles bought four different error shapes and no information about which
axis was wrong. The error is *downstream* of the mistake, so each iteration
only ever revealed the shape of my last guess, not the structure of the bug.

The artefact of this: one cycle returned `BUILD=137` — SIGKILL, almost
certainly OOM under load 20 — while the *test* still ran, off a stale binary
built before the edit. It produced an error I nearly reasoned from. The error
was real for that binary and meaningless for my code.

Two further edits in the same stretch were themselves broken — an
invalid `pub debug fn` and a duplicate comment block that ate a function
signature. Both were caught in the session and never committed, so the
history is clean, but they were the same failure: acting fast on a
slow feedback loop instead of re-reading the file after an edit.

## What to do instead

One build, both diagnostics, then fix:

```rust
eprintln!("after reshape: {:?}", qkv.dims());
eprintln!("after to_heads: {:?}", q.dims());
```

That is 30 minutes of elapsed time instead of 80, and it yields the actual
layout rather than its shadow.

The generalisable lesson is not about tensors: **when the error is downstream
of the mistake, do not iterate — instrument.** A cheap build that prints the
intermediate state beats an expensive build that reports the symptom.

## The test that did work

`the_frame_axis_becomes_the_attention_sequence` caught bug (1) above, because
it asserts the **layout** — `assert_eq!(seq.dims(), &[36, 4, 8])` — rather than
the output value. A test asserting only "the forward ran" would have passed
with the wrong axis and a wrong number.

Assert layout at boundaries. Assert behaviour at the top.