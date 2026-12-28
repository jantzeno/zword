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
the sample and do not establish semantic correctness.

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

To retain the normalized observations, add `--save-trace /private/states.tsv`.
Choose a new file outside the input and reference directories. Pass the
result to `snes-export --trace` to repeat the analysis locally.
