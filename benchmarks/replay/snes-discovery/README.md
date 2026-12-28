# SNES disassembly replay

Run an optional round-trip check on local cartridge images. The Rust tests
use synthetic inputs. Keep images, reference projects, traces and generated
assembly outside the repository.

Use Python 3.9 or newer, Make and WLA-DX with `wla-65816` and `wlalink`.
Mixed CPU and Super FX projects also need `wla-superfx`.

```sh
cargo build --locked --bin zword
python3 -B benchmarks/replay/snes-discovery/replay.py target/debug/zword /path/to/inputs
```

Supply a cartridge tree, a single hardware directory or a parent with a
`ROMS` subdirectory. The harness searches recursively for `.sfc` and
`.smc` files, ignoring symbolic links and unrelated files. Headers select
the hardware family independently of directory names. The harness checks
the secondary CPU view for SA-1 cartridges. Unsupported inputs fail.
The harness uses a temporary store and build directory. It reports aggregate results without filenames,
titles, hashes or individual cartridge measurements.

Each run checks header and checksum validity, byte accounting, reset
mapping, instruction boundaries in the generated source, and a byte-for-byte
rebuild including any copier prefix. Copies with the same payload must
produce the same CPU instruction boundaries. For mixed projects it also
checks the processor selected by each view and follows a launch reference
between processors.

To include sound snapshots, add `--snapshots /path/to/snapshots`. This
requires `wla-spc700`. The harness recursively checks `.spc` files in that
directory, compares discovered and exported instruction counts, and
verifies that the rebuilt file includes all original metadata.

## Optional pseudocode checks

Add `--pseudocode 2` to sample up to two routines from each processor
view, including a saved trace view when a reference is supplied. Choose
a sample size from 1 through 32. The harness checks the first 32 entries
and takes routines up to 4,096 code bytes so each fits the instruction
budget. It verifies that the pinned first page has source spans and
tokens, checks that the effect counts add up, and prints aggregate
routine, instruction, block and structure counts. These counts describe
the sample and do not establish semantic correctness. The replay also
counts ambiguous widths in saved diagnostics, including gaps after a
status pull. It summarizes up to 256 candidates per view by reason and
reports how many were omitted. Native status pull counts cover the main
CPU views. A known successor requires both widths at the following
instruction in the same bank. The replay prints total wall time per CLI
command, including startup and store access.

## Optional reference comparison

To measure discovery against a private listing, add
`--reference /path/to/input.sfc /path/to/project`. Select an input from
the directory being tested. The project must provide a compatible
`tools/scripts/review_game.py` and a `corpus` of complete, unmodified
captures. Only select trusted projects because the harness imports that
Python module and its dependencies.

The harness compares static and trace-assisted instruction starts and
lengths with the listing. Precision is the matching count divided by all
emitted CPU instructions. Recall divides the same count by all reference
instructions. A matching rebuild alone cannot establish code boundaries.

Each reference view also reports distinct indirect site and destination
pairs, the overlap between observed and pointer-derived pairs, RAM
writer links, calls identified by return frames and matching observed
continuations. The replay checks the distinct observed pair count
against the input trace after filtering out unobserved endpoints.
These counts measure relationships separately from instruction recall.

To retain the normalized observations, add `--save-trace /private/states.tsv`.
Choose a new file outside the input and reference directories. Pass the
result to `snes-export --trace` to repeat the analysis locally.

With `--assets` or `--save-capture /private/evidence.json`, the reference
check also normalizes available CPU register samples, individual verified
video writes and decompression starts into a version 2 capture. The
harness rebuilds a separate view with both observations selected, checks
the listing again and pages through asset candidates to verify stream
starts. Only `--save-capture` keeps the JSON. Choose a new path outside
both input trees and keep the file private. It can contain payload bytes.
To reproduce that view use `snes-analyze` with both `--trace` and `--capture`.

## Optional data and asset checks

Add `--assets` to export each view into a fresh temporary directory and
verify that the physical partition covers the payload once. The replay
compares every exported raw file with its input range, checks preview
paths, PNG signatures and WAV lengths, and rejects bulk exports of
unconfirmed ranges. It reports aggregate bytes, verified raw ranges,
dependencies, diagnostics and overlap counts. The totals include the
additional trace view when selected. A raw match verifies byte preservation
only.

With `--reference`, the optional `corpus/analysis/asset-inventory.tsv`
and `asset-rom-coverage.tsv` supply known extents and data ranges for
the trace view. A range inside known data can be a small part of a
larger asset. Exact extents count distinct matching pairs of start offset
and length. The replay checks each exported record index against the raw
table, including input file offsets. It reports parent table matches as a
subset of exact extents and compares distinct row extents separately.
Speculative tables only contribute to the candidate count.
The replay compares stream offsets in `decompress.tsv`
and looks for matching sequences in `proof-vram.bin`, `proof-oam.bin`
and `proof-cgram.bin` when present. It tests ranges of at least 16 bytes
with four or more distinct byte values. Matching a snapshot cannot
identify the source of a transfer or prove a format. The harness reads
these files locally and prints counts only.
