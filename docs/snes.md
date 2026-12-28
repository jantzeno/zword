# SNES disassembly

Zword reads SlowROM and FastROM LoROM (32 KiB banks) and HiROM (64 KiB banks), up to
4 MiB. It recognizes the cartridge from its internal header, without relying
on the filename. ROMs can have a 512-byte copier prefix. A file must have
one plausible header with a valid checksum/complement pair and a reset
vector in ROM. A payload checksum mismatch is reported and the stored
bytes are preserved. Standard map bytes are `$20` and `$30` for LoROM, `$21` and `$31` for HiROM,
with cartridge types `$00` through `$02`. Zword accepts the unusual LoROM
map byte `$53` only for a ROM-only cartridge whose
declared size and full checksum match. Inspection reports a mapping warning.
HiROM uses the full banks at `$C0–FF` as canonical addresses. Reset and
interrupt vectors still enter bank zero through the upper-half mirror.

## Inspect and disassemble

```sh
zword inspect game.sfc
zword import game.sfc
zword read-native-bytes "$id" 0x008000 --length 16
zword instructions-at "$id" 0x008000 --count 8
zword instructions-at "$id" 0x808100 --snes-mode m16x8
```

Set `id` to the `binary_id` from the import. Use 24-bit hexadecimal CPU
addresses. For example, `0x008000` and `0x808000` refer to the first
payload byte on LoROM. An instruction's `file_offset` counts from the start of the
original input, including any prefix. Work RAM and I/O have no ROM backing.
The segment list includes mirrors. An executable mapping can also hold data.

On MCP, use `import_artifact`, `inspect_artifact` and `instructions_at`.
For example, call `instructions_at` with the following arguments after import.

```json
{"binary_id":"<id>","address":"0x808100","snes_mode":"m16x8","count":8}
```

Each window starts at the supplied boundary and reads up to 64 instructions
in order. The reset entry defaults to emulation mode. Elsewhere the
initial widths are unknown. Choose `emulation` or a native mode
(`m8x8`, `m8x16`, `m16x8`, `m16x16`). The first number gives the accumulator
width and the second gives the index width in bits.

The decoder tracks E, M, X and carry through mode changes. It loses
knowledge across calls and unconditional transfers in a linear window.
When `next_address` is present, pass `next_snes_mode` back unchanged
as `--snes-mode` or `snes_mode` to continue. A question mark in that
value means an unknown flag. If the next immediate needs an unknown
width, the window reports `unknown_snes_width` and the original opcode.
Resume there with an explicit mode supported by other evidence.

## Browse routines and references

Pass a ROM path or imported ID to use static discovery. Save an analysis
when you want to select captured instruction states explicitly.

```sh
zword snes-analyze game.sfc --trace states.tsv
# Set view to the returned binary_id.
zword functions "$view" --limit 16
zword find-function "$view" L000000
zword function-at "$view" 0x008001
zword xrefs "$view" 0x008100
zword callers "$view" L000100
zword callees "$view" 0x008000
zword function-coverage "$view"
```

In MCP, import the ROM and TSV separately with `import_artifact`. Call
`snes_analyze` with the ROM's `binary_id` and the optional TSV's `trace_id`.
Use its returned `binary_id` with `list_functions`, `find_function`,
`function_at`, `xrefs`, `callers`, `callees` and `function_coverage`.

The saved view records a versioned recipe and verified input identities.
Discovery is reconstructed from those snapshots. The original ROM keeps its
static behavior. Instruction windows still take an explicit mode. Export
accepts a view ID directly and rejects replacing its saved trace.

A routine owns instructions reachable from its entry, including disjoint
blocks. Shared tails and intervening data can have no unique owner. Results
are partial because undiscovered code can add routines and references.
Names use headerless ROM offsets. References retain the encoded CPU address
even when a query uses a mirror. A transfer has one row per mapped
site, destination and kind. `evidence` gives the primary reason and
`evidence_sources` lists the supporting observations and deductions.
A matching return identifies a `call` with `stack_call` evidence.
Other destinations of the jump can remain branches.

For a jump through RAM, `pointer_writers` lists stores seen at that
dispatch site across the analyzed paths. Query a store address with
`xrefs` to see its `pointer_source` references. These references do
not add callers. Pseudocode also names the stores and ROM pointer
sources. A dispatch with remaining uncertainty keeps an unknown
default even when just one target has been observed.

## Review uncertain code

Use `snes-candidates` or MCP `snes_candidates` with a binary ID. Each page
contains unresolved transfers and discovery issues for the selected
processor. A null target means the destination is unknown. A pointer is
the address of a slot or table. Each issue or transfer includes the
blocking opcode, the missing evidence and any applicable numerical
limit. Follow `next_offset` until it is null.

```sh
zword snes-candidates "$view" --offset 0 --limit 20
zword snes-refine "$view" --expected-revision 0 --edits '[
  {"key":"routine","kind":"entry","address":"008100","mode":"m16x8"},
  {"key":"name","kind":"label","address":"008100","name":"DrawFrame"},
  {"key":"note","kind":"comment","address":"008100","text":"Updates the display"}
]'
zword function-at "$view" 0x008100
zword snes-export "$view" --revision 1 --output reviewed
```

Choose addresses and mode from your own evidence. Give each decision a
short key using letters, digits, underscores or hyphens. Addresses are
hex strings with an optional `0x` prefix. Supply sizes and counts as
JSON integers. Each edit has `key`, `kind` and the fields below.

| Kind | Fields | Effect |
| --- | --- | --- |
| `entry` | `address`, `mode` | Start a routine with the selected processor. Use a CPU mode for 65C816 or SA-1, an optional GSU state for Super FX and no mode for SPC700. |
| `target` | `address`, `target` | Supply a destination for a reachable indirect transfer at `address`. |
| `data` | `address`, `length` | Keep the range as literal bytes. |
| `table` | `address`, `site`, `count`, `width` | Reserve 1–256 little-endian pointers as data and follow them from an indirect transfer at `site`. Width 2 keeps the site bank and width 3 includes a bank. |
| `map` | `address`, `target`, `length` | Identify a contiguous ROM range copied to WRAM in bank `7E` or `7F` for discovery. |
| `label` | `address`, `name` | Add a source alias alongside the stable label. Use an ASCII letter followed by 1–63 letters, digits or underscores. |
| `comment` | `address`, `text` | Attach a single line of up to 512 bytes. |
| `remove` | none | Delete the decision identified by the key. |

MCP `snes_refine` takes `binary_id`, an `edits` array and optional
`expected_revision`. Reusing a key on the same processor replaces its
decision. A batch of up to 256 edits is validated together. A stale
revision, overlapping reservations, a header edit or a conflict with
recorded instruction boundaries rejects the batch.

List decisions with `zword annotations "$view" --kind snes_review`.
Decisions use zword's annotation history on the saved CPU view. Its
secondary processor shares this revision. A different trace selects a
different history. Browsing and export use the latest revision by default.
Pin an earlier revision with `--revision` when regenerating. Revision zero
omits review decisions. Keep lasting edits in zword and export into a
fresh directory each time.

## Inspect hardware references and pseudocode

```sh
zword xrefs "$view" INIDISP
zword xrefs "$view" 0x00420b
zword decompile "$view" 0x008000 --text
zword decompile "$view" L000000 --evidence
```

Hardware references distinguish reads, writes and read-modify-write
instructions when the bank and effective address are known. DMA setup
can identify a source address and the first destination register.
When known, pseudocode includes the channel, count, transfer mode and
source step. The data catalog keeps speculative formats separate. Check
`analysis.json` for register accesses and DMA sources.

Use `decompile` on a discovered routine by name or address. Select the
CPU, SA-1, Super FX or SPC700 view with its binary ID. A saved trace
affects only the selected view. Each request covers one routine with
up to 4,096 instructions.

For shared 65C816 and SA-1 routines, `--snes-mode` selects an entry state
for one decompilation. MCP `decompile` accepts `snes_mode`. Choose
`emulation`, `m8x8`, `m8x16`, `m16x8` or `m16x16`. For example, run
`zword decompile "$view" "$entry" --snes-mode m16x8 --detail full`.
The selection must agree with known entry flags. It is saved in the
decompilation pin and leaves discovery, reviews and assembly unchanged.
Without a selection, conflicting widths produce an inline gap. Even a
selected path may lose its width after a status pull from unknown memory.
Use the instruction style or diagnostics to inspect the reason.
A saved native stack position can recover an earlier status when the
frame is intact. Overlapping writes and unknown stack changes can
invalidate that evidence. Structured output can show conditional returns
and switches with a known pointer table. Instruction style retains
the original control transfers.

```sh
zword decompile "$view" 0x008000 --snes-style instruction --text
zword decompile "$view" 0x008000 --detail full --evidence
zword read-decompilation "$view" "$entry" "$pin"
zword read-decompilation-diagnostics "$view" "$entry" "$pin"
zword read-semantic-document "$view" "$entry" "$pin" ssa
```

The default `structured` style combines a comparison and a branch when
the flag definition reaches the branch. Single-entry regions can become
nested `if`, `else`, `while` or `do` blocks. A recognized zero-based X or Y
loop with a guaranteed first iteration can become a `for` loop. Indexed
ROM reads use `data_XXXXXX` names based on payload offsets. Pass the name
to `xrefs` to inspect reads and potential indexed bases. Reviewed assets
appear in notes at referencing instructions. Short, straight-line
callees may show incoming registers and a summary of writes. A switch lists known
destination addresses and keeps a default for unknown targets. Other
edges remain jumps. Choose `instruction` for one labeled line per
recorded instruction. MCP `decompile` accepts `snes_style` with the
same values.

On 65C816 and SA-1, `A8` updates only the low byte of the accumulator.
Narrow X and Y writes clear their high bytes. `P.X` and `P.M` select
widths. The renderer shows register inputs when an entry block reads
incoming values, and identifies stack slots inside known native pushes.
It makes no calling convention assumptions. Unknown banks, direct page
bases and pointer reads stay symbolic. Low RAM mirrors use the canonical
WRAM address for `global_name` annotations. For example, name a word
at offset 16 with the following command.

```sh
zword annotate "$view" --kind global_name --address 0x7e0010 --value counter
```

Super FX output uses the saved ALT and register selectors. A transfer
marked `after_delay` evaluates the condition before the slot and transfers
after it. SPC700 output uses the snapshot's 16-bit address space and
keeps direct-page selection explicit when unknown. Look for `gap`
comments in structured text and detailed reasons in diagnostics or the
instruction view on operations such as decimal arithmetic,
device effects, unknown call clobbers and unsupported instructions.
Rendered code is partial even if all recorded instructions have effects.

In a full answer, set `entry` to the returned address and `pin` to
`decompilation.artifact_id`. Use `read-decompilation` or MCP
`read_decompilation` to page the saved result. The graph fixes processor
state, review names, comments, revision and style. Running
`decompile-id` with that graph pin replays the same decisions. Ordinary
annotations are applied when presenting a fresh answer. The IR and SSA
documents retain the machine effects and definitions. In the SSA
document, `snes_origins` maps token origin IDs to instruction indexes
and their addresses. Coverage counts instructions independently of how
many lines a structured region uses.

## Browse data and extract assets

```sh
zword snes-analyze input.sfc
zword snes-data "$view" --offset 0 --limit 20
zword snes-assets "$view" --evidence candidate
zword snes-assets "$view" --kind palette --address 0x008120
zword snes-asset "$view" "$key"
zword snes-assets "$view" --kind records
zword snes-asset "$view" "$table" --records --offset 0 --limit 20
zword snes-asset "$view" "$table" --record 2
zword xrefs "$view" "$key"
zword snes-extract "$view" --output gallery
zword snes-extract "$view" "$key" --revision 1 --output selected
```

Use the returned `binary_id` for `view`. A raw input ID gives static discovery
without review decisions. The four asset commands accept `--revision` for a
saved view. List filters include `--kind`, `--processor`, `--address` (hex) and
`--evidence`. Page with `--offset` and `--limit` (1–256). The detail command
pages references and reports dependencies, preview sizes and diagnostics.

`snes-data` partitions the payload into code, header, data and unknown
ranges. Each byte counts once. `shared_bytes` and `conflict_bytes` are
additional measures of overlap. A range lists up to 32 logical owners.
Use `snes-assets --address` for all matching assets. For SPC, offsets start
at ARAM byte zero and file offsets include the 256-byte prefix.

`snes-assets` lists logical ranges by stable key. Evidence can be
`reviewed`, `observed`, `inferred` or `candidate`. Unknown physical ranges can
also be filtered by `unknown`. A known read proves only its operand width.
A DMA reference can establish a contiguous source when count, direction,
bank and stepping are known. A fixed source consumes one byte. A VRAM
transfer alone leaves bit depth and map layout open for review. SPC sample
candidates use the DSP directory, voice sample numbers and BRR end flags.
Stored and decoded lengths can differ. Gaps in discovery can leave valid
data unrecognized. Check `catalog_limited` for the 16,384-asset limit.

A bounded index can establish an array extent or a table of two- or
three-byte pointers. Counted copy loops and block moves can establish a
source range. DMA records include the port sequence for each transfer
mode. An HDMA table must terminate in bounds. Indirect payloads are
listed separately when their bank and length are known. Configured
graphics bases and addressing can narrow a VRAM upload to a particular
format. Conflicting interpretations remain candidates. Normal SA-1 DMA
and variable-length reads can expose ROM ranges. Character conversion
from RAM does not establish a ROM source. In SPC snapshots, an immediate
DSP register selection and sample-number write can suggest additional
samples in the snapshot directory. These remain candidates.

### Fixed-width records

A run of three or more adjacent reads of the same width can form a
single inferred table. If the same instruction reads the first field
at a regular interval across at least three complete rows, the interval
can establish a wider record. A bounded strided index can also establish a
table when the fields read in one routine cover a complete row. Neither
case proves the meaning of the fields. Four or more equally spaced
indexed bases by themselves suggest a candidate. The final base bounds
the preceding row and supplies no length of its own. These groups stay
within one bank and stop at code, reserved ranges and the header.

Use the table key for `$table`. The default detail page lists references
to the whole table. `--records` lists zero-based rows and reference counts.
`--record N` pages the references inside row N. MCP `snes_asset` accepts
`records: true` or `record: N` with the same `offset` and `limit` fields.
A reference to an indexed base alone does not prove every row was read.

Extraction writes one raw file and a JSON index under `tables/`. Each
row includes its address, length, payload `offset`, input `file_offset`
and `raw_offset` within the extracted file. A reviewed layout can replace
a suggestion by rejecting the old key and adding an asset in one batch.

```sh
zword snes-refine "$view" --edits '[
  {"kind":"reject","key":"dismiss","asset":"<suggested key>"},
  {"kind":"asset","key":"rows","address":"8400","length":120,
   "format":"records","params":{"width":10}}
]'
```

### Optional capture

Supply `snes-analyze input.sfc --capture evidence.json` or pass the imported
`capture_id` to MCP `snes_analyze`. A trace and capture can be selected
together. Each combination has its own view ID and review history. An
unselected capture has no effect. The following synthetic example assumes
the source bytes at offset 32 agree with the supplied hexadecimal bytes.

```json
{
  "version": 1,
  "binary_id": "<original imported input ID>",
  "events": [
    {"processor":"65c816","pc":32768,"access":"transfer","offset":32,
     "length":4,"space":"cgram","target":0,"bytes":"00001f00"}
  ]
}
```

Numbers are decimal. Each event describes a contiguous range of stored
bytes at payload `offset` and a byte offset `target` in `rom`, `wram`, `vram`,
`cgram`, `oam` or `aram`. CPU `pc` is optional. The processor must be present
in the input. Use `read`, `write`, `transfer` or `snapshot`. The last requires
`bytes`. Any supplied bytes must match the source exactly. Only report
mappings established by the capture. Split noncontiguous transfers into
separate records. The catalog groups consecutive transfer events when
both offsets advance together within a source bank and the processor,
PC and destination space agree. It retains each reference and reports
the event count. Grouping does not imply a single hardware transfer.
The limit is 8 MiB and 16,384 records across all arrays.

Version 2 also accepts main CPU instruction samples and compressed stream
observations for cartridge inputs. Supply any combination of `events`,
`states` and `streams`. This example assumes a matching indexed jump.

```json
{
  "version": 2,
  "binary_id": "<original imported input ID>",
  "states": [
    {"pc":32769,"opcode":124,"emulation":false,"status":0,
     "status_mask":48,"x":2,"dp":0,"db":0}
  ],
  "streams": [{"offset":64,"pc":32769,"decoded_length":3}]
}
```

A state describes the instant before an instruction. Supply the CPU
address, opcode, emulation flag and status. The optional status mask
defaults to 255. Include M and X in the mask and clear unobserved bits
in the value. Supply known registers as `a`, `x`, `y`, `s`, `dp` and
`db`. The accumulator includes its high byte. An optional `next_pc`
must itself be observed in the selected evidence. Array order implies
no control flow. Instruction bytes, widths, boundaries and register
ranges are checked before the view is saved.

At a pull instruction, a sample with a known `s` can also supply
`stack_bytes` as hexadecimal bytes in pull order, starting at the next
stack location. For example, `"opcode":40, "s":511, "stack_bytes":"20"`
reports the status byte read by `PLP`. Supply exactly one byte for
`PLP` or `PLB`, two for `PLD`, and the current register width for
`PLA`, `PLX` or `PLY`. This is local evidence for that sample. A later
pull needs its own evidence. Conflicting status restores can still
leave an ambiguous width.

A stream requires its stored payload `offset`. Optional fields are
`pc`, stored `length`, `decoded_length` and destination `output_wram`
as a byte offset in WRAM. An unknown stored length appears as
`length: null` in `snes-assets`. The marker owns no bytes and cannot be
extracted. Bounded probes for `lc_lz2` and `byte_rle` begin only at
reported starts. Matches appear as separate candidates and must agree
with any supplied lengths. If a forward DMA reads the exact reported
WRAM output range, `source.possible_upload` shows a matching transfer.
The address match cannot establish timing, codec or stored length.
Review candidates before using the decoded bytes.

### Review formats and dependencies

An `asset` decision describes stored bytes independently of the assembly
classification. The length is in bytes, starting at the supplied hex
address. The resulting key starts with `cpu-`, `sa1-` or `gsu-` according
to the selected view. Use keys from the listing for dependencies.

```sh
zword snes-refine "$view" --edits '[
  {"kind":"asset","key":"colors","address":"8120","length":32,"format":"palette"},
  {"kind":"asset","key":"tiles","address":"8200","length":512,"format":"tiles4",
   "params":{"palette":"cpu-colors","width":8}},
  {"kind":"asset","key":"map","address":"8400","length":32,"format":"tilemap",
   "params":{"tiles":"cpu-tiles","palette":"cpu-colors","width":4}}
]'
```

To dismiss a match, add `{"kind":"reject","key":"dismiss","asset":"<asset key>"}`
as an edit. Remove the decision with `{"kind":"remove","key":"dismiss"}`.
A reviewed definition survives a candidate rejection. Use the existing
`data` or `table` decisions separately to reserve bytes for WLA-DX.

| Format | Interpretation and output |
|---|---|
| `raw` | Stored bytes. Use this for unfamiliar encodings and scripts. |
| `tiles2`, `tiles4`, `tiles8`, `mode7` | Planar or packed 8×8 tiles, PNG. Optional `width` in tiles and `palette` key. Uncolored tiles use grayscale. |
| `palette` | Little-endian BGR555 entries, swatch PNG and RGBA JSON. |
| `tilemap`, `level` | Row-major map words or byte grid. Set `width` in cells, optional `height`. JSON includes flips and priority for map words. Set `tiles` for PNG and optionally `palette`. |
| `oam` | Complete 544-byte OAM image. JSON components and optional base-tile sheet in object order with a 4 bpp `tiles` key. |
| `brr`, `directory` | BRR blocks to mono WAV with optional byte `loop_offset` and preview `rate` (default 32000 Hz), or pairs of ARAM start and loop pointers to JSON. |
| `text` | Printable UTF-8 with optional trailing NUL to TXT. |
| `records` | Set `width` in bytes (1–4096). The stored range must contain 1–65,536 complete, uncompressed rows. Raw table and JSON index. |
| `table`, `pointers`, `script` | Little-endian rows to JSON and CSV. Set `width` in bytes (1–4 for numbers, 2 or 3 for addresses). Optional `bank` for short addresses. Script listings cover pointer directories only. |

For a known compressed range set `params.compression` to `lc_lz2` or
`byte_rle` (first byte is the escape tag, tag and zero terminate).
Decoding is bounded to 4 MiB. The manifest records consumed bytes and
decoded size. Image previews are bounded to 4096 per side and 4,194,304
pixels. Invalid formats and unavailable dependencies preserve the source
range and report a diagnostic.

### Export and MCP

Choose a new directory each time. Open `index.html` locally to search by
key, address or routine, compare palettes, zoom images and play samples.
`manifest.json` lists files, parameters and the first 32 references per
asset. `coverage.json` describes the whole input. Bulk exports omit
candidates and conflicts unless `--include-candidates` is set. Selecting a
key includes confirmed dependencies. Code and header overlaps get raw bytes
only. The export limit is 8,192 assets and 256 MiB. Keep inputs, captures
and generated files private.

MCP `snes_data`, `snes_assets` and `snes_asset` use the same fields and
pagination. `snes_extract` takes `binary_id`, `key`, optional `revision`
and optional `max_bytes`. It saves one asset and available previews as child
snapshots in the store, with origin IDs for `read_child_origin`. The total
is bounded to 32 MiB or the server limit, whichever is smaller.


## Inspect a sound snapshot

```sh
zword inspect snapshot.spc
zword snes-analyze snapshot.spc
zword snes-export snapshot.spc --output sound
make -C sound
cmp snapshot.spc sound/snapshot.spc
```

A standalone SPC v0.30 snapshot supplies a 16-bit program counter, CPU
registers and 64 KiB of ARAM starting at file offset `0x100`. Navigation
uses ARAM addresses. Discovery follows direct control flow from the
saved PC and reviewed entries. Use `xrefs` on registers such as `DSPDATA`
for direct and absolute MOV accesses with a known address. An unresolved indirect transfer is a
candidate. SPC700 instruction windows use fixed widths. Rebuild with
`wla-spc700` and `wlalink`. The project preserves the file prefix, DSP
state and trailing metadata. This workflow requires a snapshot supplied
separately from the cartridge.

## Follow SA-1 execution

For map byte `$23` and type `$34` or `$35`, select `sa1_binary_id` from
`snes-analyze` for secondary CPU navigation. The host retains
`binary_id`. Both use 65C816 modes. Discovery follows known reset and
interrupt vectors when the host releases reset. Use `xrefs` on `CCNT`,
`SCNT` or the vector registers to inspect communication.

The static image uses the reset map with canonical banks `C0–FF`.
Discovery follows known Super MMC projections. Ambiguous mappings, code
copied to internal RAM or BW-RAM, and concurrent changes in mapping can
leave gaps. Shared physical code can have conflicting processor ownership.
The project assembles both processors' instructions with `wla-65816`.

## Follow Super FX launches

For Super FX LoROM cartridges up to 2 MiB (types `$13–15` and `$1A`),
`snes-analyze` and MCP `snes_analyze` return two IDs. Use `binary_id` for
the 65C816 and `superfx_binary_id` for the graphics processor (GSU).
Both views use the same headerless offsets and stable labels. The
processor selected by the ID determines address mapping and decoding.

Use the CPU site and graphics entry from one of the launch references
in the exported project's `analysis.json`. Supply them as hexadecimal
addresses in `site` and `entry`.

```sh
zword snes-analyze game.sfc
# Set cpu and fx from binary_id and superfx_binary_id.
zword callees "$cpu" "$site"
zword callers "$fx" "$entry"
zword xrefs "$fx" "$entry"
zword instructions-at "$fx" "$entry" --count 8
zword functions "$fx" --limit 16
```

A launch reference connects the CPU write to R15 with the GSU entry.
The walk tracks the program bank and R15, including common launch
wrappers reached through an identified ROM-to-WRAM copy loop. For
relocated code, the reported CPU site is the ROM source address.
Launch recognition and routine boundaries are inferred. The GSU walk
tracks constant registers, LINK, branches, loops and one-byte delay
slots. Unresolved register transfers, multi-byte delay slots and
conflicting prefixes limit discovery. The trace format covers the CPU only.

An interactive GSU window starts with no prefixes. Pass `next_snes_mode`
back to preserve ALT, WITH and register selections across pages. Start at
the prefix when decoding an alternate instruction directly.

## Export a WLA-DX project

```sh
zword snes-export game.sfc --output generated
make -C generated
cmp game.sfc generated/game.smc
```

Export accepts a file or imported binary ID and uses the usual `--store`.
Choose a new directory in an existing parent. A previous project is
never overwritten. The generated source is self-contained and contains
the entire ROM. Keep it private along with the original and the store.

Install Make, `wla-65816` and `wlalink` to rebuild (tested with WLA-DX
10.9a). Each source bank represents one physical bank. A label such as
`L000100` refers to a hexadecimal offset in the headerless payload.
Operands retain their encoded width and bank. The header and vectors
are literal bytes so rebuilding after an edit does not repair checksums.
For a prefixed input, Make builds the payload as `game.sfc` and prepends
`src/copier.bin` to produce `game.smc`. The symbol file is `game.sym`.

When Super FX instructions are found, Make also uses `wla-superfx` to
assemble `src/gsu.asm`. CPU banks include only the corresponding ranges
from the newly linked `gsu.bin`. The source shows individual prefix bytes
as instructions and annotates affected instructions with their effective
mnemonic. The summary reports CPU and Super FX instruction counts
separately. `analysis.json` records up to 4,096 launch references.

Discovery starts at valid vectors and follows direct calls and branches.
A caller resumes on a matching return. The walk tracks balanced status
saves, register constants, direct page, data bank, and bounded word tables.
A same-bank short return after a long call leaves a saved bank byte.
`analysis.json` lists up to 4,096 unresolved transfers under `candidates`.
Addresses are in the originating processor's address space. A
`gsu_register` candidate with a null target means the
destination is unknown. A `pointer_location` identifies the
operand location, which may be in RAM. It does not assert a destination. Indirect dispatch, nonstandard
return sequences and ambiguous widths can leave large regions undiscovered.
The walk tracks known arithmetic, carry, status bytes, mirrored RAM and
ROM-backed copies. It keeps up to 32 known RAM bytes and 16 copy spans
per path. Writes invalidate overlapping evidence. Unknown reads stay
unknown. The walk follows bounded X and Y selectors and split pointer tables
when consecutive loads and stores establish the low, high and optional
bank bytes. Within the same RAM budget, a stored selector or table
address survives independent writes and balanced calls. A partial
overwrite invalidates a symbolic word. At joins the value and the
writing instruction must each agree to retain that fact. Index changes
preserve a proven range only when the result fits the register.

A single observed indirect destination can carry the caller's facts
when both ends agree with its CPU mode. The walk keeps partial
register samples separate from vector paths so each can independently
establish a selector. A capture with `next_pc` pairs the destination
with that sample's registers. Multiple compatible
destinations without such a pairing remain independent starts. A
witnessed return can confirm a matching continuation on the stack.

A known address pushed onto the stack can prove a computed return
destination. A jump through a pointer can act as a call when the
callee consumes that pushed return frame and resumes immediately after
the jump. An unmatched push alone does not establish a call.
An adjusted return address can skip inline data.
Loops with changing selectors or RAM can take up to 32 extra paths
and 4,096 additional steps per walk. The per-path write budget is 64 KiB.
Call depth is limited to 32 with up to 64 contexts for a given call site,
target and parent call site. The global discovery budget still applies.
Super FX can follow computed register targets when the inputs and
operation are known. Delay slots still execute before the transfer.
A known indirect operand may identify a pointer location without proving
the size of its table. Unresolved regions stay editable as `.db` lines.
The export summary distinguishes observed, inferred, pointer, header,
conflicting and unclassified bytes. `analysis.json` includes the first
4,096 issues by headerless offset. A partial analysis can still reproduce
the input exactly. SNES sweeps are unsupported.

The export summary and `analysis.json` include `indirect` counters for
65C816 indirect jumps and calls. `pairs` counts distinct mapped
instruction pairs with pointer or observed evidence. The overlap is
`corroborated_pairs`. `pointer_writers` counts distinct jump-to-store
links and `stack_calls` counts destinations confirmed by a constructed
return frame. `observed_resumes` counts call-to-continuation pairs
confirmed by a witnessed return, including returns from direct calls.
These counters describe the selected view. A trace can make more
pointer reads reachable.

## Add instruction observations

```sh
zword snes-export game.sfc --output observed --trace states.tsv
```

Use a tab-separated file up to 32 MiB with these columns.
Values below illustrate the format for an opcode at payload offset zero.

```text
offset	opcode	status_mx	emulation
000000	78	30	1
```

An optional fifth column, `next_offset`, gives a witnessed successor's
headerless hexadecimal offset or `-` for no observation. Both endpoints
must occur as instructions in this file. Repeat a row to supply multiple
successors. Row order carries no information about execution order.

All numeric fields are hexadecimal. `status_mx` contains only the M and X flags
(mask `30`), and `emulation` is 0 or 1. Blank lines and lines beginning
with `#` are ignored. Each observation must match the ROM opcode and fit
within a bank. Multiple modes at one offset must agree on length.
Incompatible observations fail before the project is created.
Only the selected export or saved view uses the trace. The [replay harness](../benchmarks/replay/snes-discovery/README.md)
shows how to normalize existing captures and check boundaries.

## References

- [DMA registers](https://snes.nesdev.org/wiki/DMA)
- [SA-1 communication and bank registers](https://wiki.superfamicom.org/sa-1-registers)
- [SPC700 registers](https://wiki.superfamicom.org/spc700-reference)
- [SPC700 opcodes](https://sneslab.net/wiki/SPC700_Opcode_Matrix)
- [W65C816S instruction set and operation tables](https://www.westerndesigncenter.com/wdc/documentation/w65c816s.pdf)
- [SNES cartridge header and checksum](https://snes.nesdev.org/wiki/ROM_header)
- [SNES memory map](https://snes.nesdev.org/wiki/LoROM)
- [Super FX registers and memory](https://sneslab.net/wiki/Super_FX)
- [GSU instruction behavior in ares](https://github.com/ares-emulator/ares/blob/master/ares/component/processor/gsu/instructions.cpp)
- [WLA-DX assembler directives](https://wla-dx.readthedocs.io/en/latest/asmdiv.html)
