# mozjpeg-sys 2.2.3, patched for Squish

This is the crates.io package unchanged except for `vendor/jccoefct.c`. It's wired in
through `[patch.crates-io]` in `core/Cargo.toml`.

**What changed:** `compress_trellis_pass` is split into `trellis_quantize_row`. When a
trellis pass starts, `trellis_quantize_all_rows` quantizes every iMCU row at once with
GCD's `dispatch_apply_f`.

**Why the output is identical:**

- Rows don't depend on each other: `lastDC` restarts at 0 on every row, and the block
  above is only taken from inside the row.
- The only state shared across rows is the `trellis_q_opt` accumulators, which are off
  by default. That mode keeps the serial path.
- Huffman statistics are still gathered row by row, in order.
- `core/src/jpeg.rs` tests the output byte for byte against mozjpeg's serial encoder.

**Upgrading mozjpeg-sys:** copy the new package here and re-apply the change to
`jccoefct.c`. The original version can be diffed against
`~/.cargo/registry/src/*/mozjpeg-sys-<version>/vendor/jccoefct.c`.
