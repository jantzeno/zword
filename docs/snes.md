# SNES cartridges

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
even when a query uses a mirror.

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
The walk limits call depth to 32 and uses the discovery candidate budget.
A known indirect operand may identify a pointer location without proving
the size of its table. Unresolved regions stay editable as `.db` lines.
The export summary distinguishes observed, inferred, pointer, header,
conflicting and unclassified bytes. `analysis.json` includes the first
4,096 issues by headerless offset. A partial analysis can still reproduce
the input exactly. SNES pseudocode and sweeps are unsupported.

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

- [W65C816S instruction set and operation tables](https://www.westerndesigncenter.com/wdc/documentation/w65c816s.pdf)
- [SNES cartridge header and checksum](https://snes.nesdev.org/wiki/ROM_header)
- [SNES memory map](https://snes.nesdev.org/wiki/LoROM)
- [Super FX registers and memory](https://sneslab.net/wiki/Super_FX)
- [GSU instruction behavior in ares](https://github.com/ares-emulator/ares/blob/master/ares/component/processor/gsu/instructions.cpp)
- [WLA-DX assembler directives](https://wla-dx.readthedocs.io/en/latest/asmdiv.html)
