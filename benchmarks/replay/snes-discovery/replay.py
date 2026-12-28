"""Local SNES replay. Never writes in the ROM or reference directories."""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory


def require(condition, message):
    if not condition:
        raise ValueError(message)


def reference(root, rom, trace, size):
    """Reuse the external project's read-only listing and three trace readers."""
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(root / 'tools/scripts'))
    from review_game import (Store, instruction_states, load_bank, is_data_directive,
                             iter_observations, rom_offset)

    expected = {}
    for bank in range(len(rom) // size):
        starts, _ = load_bank(bank, rom)
        for pos, length, _, body in starts.values():
            if not is_data_directive(body):
                expected[pos] = length
    states = set()
    edges = set()
    store = Store(root / 'corpus')
    for run in store.runs():
        if run['status'] != 'complete' or run['provenance']['modifications']:
            continue
        require(run['metadata']['rom_sha256'] == hashlib.sha256(rom).hexdigest(),
                'capture belongs to a different ROM')
        if 'resource-observations.tsv' in run['artifacts']:
            for row in iter_observations(store.read(run, 'resource-observations.tsv')):
                if row['kind'] != 'successor':
                    continue
                src, dst = (row['value'][k] for k in ('source', 'target'))
                a, b = rom_offset(src['pc']), rom_offset(dst['pc'])
                if a is not None and b is not None and rom[a] in (0x6c, 0x7c, 0xdc, 0xfc, 0x60, 0x6b):
                    edges.add((a, rom[a], src['m']*32 + src['x']*16, src['e'], b))
        for pos, op, mx, e, raw in instruction_states(store, run):
            if pos is None:
                continue
            require(pos in expected and rom[pos] == op, f'unexpected start {pos:06X}')
            if raw is not None:
                require(raw == rom[pos:pos+expected[pos]], f'trace bytes differ at {pos:06X}')
            states.add((pos, op, mx, e))
    require(expected and states, 'missing reference instructions or observations')
    with trace.open('x') as f:
        f.write('offset\topcode\tstatus_mx\temulation\tnext_offset\n')
        for row in sorted(states):
            f.write('%06X\t%02X\t%02X\t%d\t-\n' % row)
        starts = {r[0] for r in states}
        for row in sorted(edges):
            if row[:4] in states and row[4] in starts:
                f.write('%06X\t%02X\t%02X\t%d\t%06X\n' % row)
    return expected, states


def listing(project, rom, size=32768):
    """Recover instruction offsets from the generated project independently."""
    starts = {}
    for bank in range(len(rom) // size):
        pos = bank * size
        for line in (project / f'src/bank{bank}.asm').read_text().splitlines():
            body, _, comment = line.strip().partition(';')
            if body.startswith('.include'):
                require(pos == size-64, 'misplaced internal header')
                pos += 64
            elif body.startswith('.incbin'):
                _, name, _, skip, _, length = body.split()
                require(name == '"gsu.bin"' and int(skip) == pos, 'misplaced Super FX block')
                pos += int(length)
            elif body.startswith('.db'):
                pos += body.count('$')
            elif body and not body.startswith('.') and not body.endswith(':'):
                raw = bytes.fromhex(comment)
                require(raw and raw == rom[pos:pos+len(raw)], f'bad instruction at {pos:06X}')
                starts[pos] = len(raw)
                pos += len(raw)
        require(pos == (bank+1)*size, f'bank {bank} length differs')
    return starts


def inputs(folder, extensions):
    def fail(error):
        raise ValueError('cannot enumerate input directory') from error
    for directory, subdirs, files in os.walk(folder, onerror=fail, followlinks=False):
        for name in files:
            path = Path(directory) / name
            if path.suffix.lower() in extensions and not path.is_symlink() and path.is_file():
                yield path


def hardware(header):
    if header['map_mode'] == 0x23 and header['cartridge_type'] in (0x34, 0x35):
        return 'SA-1'
    if header['cartridge_type'] in (0x13, 0x14, 0x15, 0x1a):
        return 'Super FX'
    return {'lorom': 'LoROM', 'hirom': 'HiROM'}[header['mapper']]


def check_graphics(run, path, project, summary):
    saved = run('snes-analyze', path)
    fx = saved['superfx_binary_id']
    require(saved['superfx_instructions'] == summary['superfx_instructions'],
            'inconsistent Super FX discovery')
    launches = json.loads((project / 'analysis.json').read_text())['launches']
    require(launches, 'missing launch evidence')
    for edge in launches:
        dest = hex(edge['target'])
        entry = run('function-at', fx, dest)
        if entry['match'] != 'entry':
            continue
        name = entry['function']['name']
        require(name + ':' in (project / 'src/gsu.asm').read_text(), 'missing launch label')
        page = run('instructions-at', fx, dest, '--count', '1')
        require(page['architecture'] == 'superfx' and
                page['instructions'][0]['file_offset'] == entry['function']['file_offset'],
                'wrong Super FX window')
        refs = run('xrefs', fx, dest, '--limit', '256')['references']
        require(any(e['kind'] == 'launch' and int(e['site'], 16) == edge['source']
                    for e in refs), 'missing CPU launch reference')
        site = hex(edge['source'])
        caller = run('function-at', saved['binary_id'], site)
        if caller['match'] == 'unresolved':
            continue
        callees = run('callees', saved['binary_id'], site, '--limit', '256')['callees']
        require(any(f['name'] == name and f['architecture'] == 'superfx' for f in callees),
                'missing Super FX callee')
        return
    raise ValueError('no launch with a resolved caller and graphics entry')


def replay(cli, root, tmp, ref, save_trace, snapshots, pseudocode):
    def run(*args):
        out = subprocess.run([cli, *args], cwd=tmp, capture_output=True, text=True)
        require(out.returncode == 0, f'{args[0]} failed')
        return json.loads(out.stdout)

    metrics = Counter()

    def sample(saved):
        if not pseudocode:
            return
        for key in ('binary_id', 'superfx_binary_id', 'sa1_binary_id'):
            view = saved.get(key)
            if not view:
                continue
            page = run('functions', view, '--limit', '32')
            routines = [r for r in page['functions'] if r['code_bytes'] <= 4096]
            for row in routines[:pseudocode]:
                pc = row['address']
                answer = run('decompile', view, pc, '--detail', 'full')
                pin = answer['decompilation']
                saved_page = run('read-decompilation', view, pc, pin['artifact_id'])
                counts = pin['coverage']
                require(counts == saved_page['coverage'] and saved_page['lines'],
                        'missing or inconsistent pinned pseudocode')
                require(counts['recorded_instructions'] == sum(
                    counts['rendered_' + k] for k in ('exact', 'partial', 'opaque')),
                    'inconsistent effect counts')
                require(all(line.get('source') and line.get('tokens')
                            for line in saved_page['lines']), 'missing instruction evidence')
                metrics[row['architecture'] + '_routines'] += 1
                metrics.update({key: counts[key] for key in (
                    'rendered_exact', 'rendered_partial', 'rendered_opaque',
                    'structured_loops', 'structured_diamonds', 'blocks')})

    def build(path, rom, prefix, trace=None):
        with TemporaryDirectory(dir=tmp) as work:
            project = Path(work) / 'project'
            summary = run('snes-export', path, '--output', project,
                          *(['--trace', trace] if trace else []))
            require(sum(summary['byte_counts'].values()) == len(rom), 'byte counts differ')
            require(not summary['limit_reached'], 'discovery budget exhausted')
            subprocess.run(['make', '-s'], cwd=project, check=True)
            require((project / 'game.smc').read_bytes() == prefix + rom, 'rebuild differs')
            require((project / 'game.sym').is_file(), 'missing symbols')
            size = len(rom) // summary['banks']
            starts = listing(project, rom, size)
            require(len(starts) == summary['instructions'], 'CPU instruction count differs')
            require(summary['snes']['reset'] % size in starts, 'missing reset instruction')
            if summary['superfx_instructions']:
                check_graphics(run, path, project, summary)
            return starts, summary

    nested = root / 'ROMS'
    folder = nested if nested.is_dir() and not nested.is_symlink() else root
    files = sorted(inputs(folder, ('.sfc', '.smc')))
    rebuilt = Counter()
    require(files, 'no cartridge files found')
    if ref:
        selected, project = (p.resolve() for p in ref)
        require(any(p.resolve() == selected for p in files), 'reference input outside the set')
    payloads = {}
    for number, path in enumerate(files, 1):
        info = run('inspect', path)
        require(info['kind'] == 'snes' and info['snes']['checksum_valid'],
                f'input {number} failed header or checksum validation')
        family = hardware(info['snes'])
        require(not info['snes'].get('unsupported'), f'input {number} unexpectedly unsupported')
        if family == 'SA-1' or pseudocode:
            saved = run('snes-analyze', path)
            sample(saved)
        if family == 'SA-1':
            secondary = run('function-coverage', saved['sa1_binary_id'])
            require(secondary['architecture'] == 'sa1', 'wrong SA-1 view')
            require(secondary['coverage']['instructions'] == saved['sa1_instructions'],
                    'SA-1 discovery differs between views')
        raw = path.read_bytes()
        offset = info['snes']['prefix_bytes']
        prefix, rom = raw[:offset], raw[offset:]
        static, summary = build(path, rom, prefix)
        rebuilt[family] += 1
        digest = hashlib.sha256(rom).digest()
        boundaries = hashlib.sha256(json.dumps(static).encode()).digest()
        require(payloads.setdefault(digest, boundaries) == boundaries, 'copier boundary drift')
        if not ref or path.resolve() != selected:
            continue
        trace = tmp / 'states.tsv'
        expected, states = reference(project, rom, trace, len(rom) // summary['banks'])
        traced, evidence = build(path, rom, prefix, trace)
        if pseudocode:
            sample(run('snes-analyze', path, '--trace', trace))
        require(evidence['observed_states'] == len(states), 'wrong number of CPU states')
        observed = {r[0] for r in states}
        require(evidence['observed_starts'] == len(observed), 'wrong number of observed starts')
        require(observed <= traced.keys(), 'missing observed instructions')
        for mode, starts in [('static', static), ('traced', traced)]:
            correct = sum(expected.get(pos) == size for pos, size in starts.items())
            print(f'{mode} precision {correct / len(starts):.2%}, recall {correct / len(expected):.2%}')
            require(correct == len(starts), f'{mode} boundaries differ from listing')
        if save_trace:
            require(not any(save_trace.resolve().is_relative_to(d) for d in (root, project)),
                    'save trace outside the input and reference directories')
            with save_trace.open('xb') as out:
                out.write(trace.read_bytes())
    for family in sorted(rebuilt):
        print(f'{family}  {rebuilt[family]} rebuilt')
    print(sum(rebuilt.values()), 'input files rebuilt byte for byte')

    if snapshots:
        captures = sorted(inputs(snapshots, ('.spc',)))
        require(captures, 'no SPC snapshots found')
        for path in captures:
            saved = run('snes-analyze', path.resolve())
            sample(saved)
            require(saved['architecture'] == 'spc700', 'wrong snapshot architecture')
            with TemporaryDirectory(dir=tmp) as work:
                sound = Path(work) / 'sound'
                summary = run('snes-export', saved['binary_id'], '--output', sound)
                require(summary['instructions'] == saved['coverage']['instructions'],
                        'SPC instruction counts disagree')
                subprocess.run(['make', '-s'], cwd=sound, check=True)
                require((sound / 'snapshot.spc').read_bytes() == path.read_bytes(),
                        'snapshot rebuild differs')
        print(len(captures), 'SPC snapshots rebuilt byte for byte')

    if pseudocode:
        require(metrics, 'no eligible pseudocode samples')
        print('pseudocode', json.dumps(metrics, sort_keys=True))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('cli', type=Path)
    parser.add_argument('snes_directory', type=Path)
    parser.add_argument('--snapshots', type=Path, help='also replay a local SPC directory')
    parser.add_argument('--reference', type=Path, nargs=2, metavar=('INPUT', 'PROJECT'))
    parser.add_argument('--save-trace', type=Path, help='keep normalized states at a new TSV path')
    parser.add_argument('--pseudocode', type=int, default=0, metavar='N',
                        help='sample up to N eligible routines per view (1..32)')
    args = parser.parse_args()
    if not 0 <= args.pseudocode <= 32:
        parser.error('pseudocode sample must be between 0 and 32')
    if args.save_trace and not args.reference:
        parser.error('--save-trace requires --reference')
    with TemporaryDirectory(prefix='zword-snes-') as tmp:
        replay(args.cli.resolve(), args.snes_directory.resolve(), Path(tmp), args.reference, args.save_trace, args.snapshots, args.pseudocode)
