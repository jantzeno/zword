"""Local SNES replay. Never writes in the ROM or reference directories."""
import argparse
import csv
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import wave
from tempfile import TemporaryDirectory


def require(condition, message):
    if not condition:
        raise ValueError(message)


def reference(root, rom, trace, size, capture=None):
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
    registers = set()
    writes = set()
    edges = set()
    store = Store(root / 'corpus')
    for run in store.runs():
        if run['status'] != 'complete' or run['provenance']['modifications']:
            continue
        require(run['metadata']['rom_sha256'] == hashlib.sha256(rom).hexdigest(),
                'capture belongs to a different ROM')
        if 'resource-observations.tsv' in run['artifacts']:
            for row in iter_observations(store.read(run, 'resource-observations.tsv')):
                if capture is not None and row['kind'] == 'instruction':
                    v = row['value']
                    if rom_offset(v['pc']) is not None:
                        registers.add((v['pc'], bytes.fromhex(v['bytes'])[0], bool(v['e']),
                                       v['m'] * 32 + v['x'] * 16, v['d'], v['dbr']))
                if capture is not None and row['kind'] == 'ppu-commit':
                    v = row['value']
                    src = v['dma_source']
                    p = rom_offset(src) if src >= 0 else None
                    if p is not None and v['space'] == 'vram':
                        require(p < len(rom) and rom[p] == v['value'], 'video transfer mismatch')
                        writes.add((v['commit_trigger_pc'], p, v['address']))
                if row['kind'] != 'successor':
                    continue
                src, dst = (row['value'][k] for k in ('source', 'target'))
                a, b = rom_offset(src['pc']), rom_offset(dst['pc'])
                if a is not None and b is not None and rom[a] in (0x6c, 0x7c, 0xdc, 0xfc, 0x60, 0x6b):
                    edges.add((a, rom[a], src['m']*32 + src['x']*16, src['e'], b))
        if capture is not None and 'decompress.tsv' in run['artifacts']:
            log = store.read(run, 'decompress.tsv')
            require(len(log) <= 8 * 1024 * 1024, 'oversized stream log')
            for row in csv.DictReader(log.decode().splitlines(), delimiter='\t'):
                if not row.get('start_cycle') or not row.get('rom_offset'):
                    continue
                event = dict(pc=int(row['pc'].replace(':', ''), 16),
                             offset=int(row['rom_offset'], 16),
                             output_wram=int(row['output_wram'], 16))
                if event not in capture['streams']:
                    capture['streams'].append(event)
        for pos, op, mx, e, raw in instruction_states(store, run):
            if pos is None:
                continue
            require(pos in expected and rom[pos] == op, f'unexpected start {pos:06X}')
            if raw is not None:
                require(raw == rom[pos:pos+expected[pos]], f'trace bytes differ at {pos:06X}')
            states.add((pos, op, mx, e))
    require(expected and states, 'missing reference instructions or observations')
    pairs = set()
    with trace.open('x') as f:
        f.write('offset\topcode\tstatus_mx\temulation\tnext_offset\n')
        for row in sorted(states):
            f.write('%06X\t%02X\t%02X\t%d\t-\n' % row)
        starts = {r[0] for r in states}
        for row in sorted(edges):
            if row[:4] in states and row[4] in starts:
                if row[1] in (0x6c, 0x7c, 0xdc, 0xfc):
                    pairs.add((row[0], row[4]))
                f.write('%06X\t%02X\t%02X\t%d\t%06X\n' % row)
    if capture is not None:
        # Captures establish individual byte mappings, not DMA lengths. Order
        # in these compact logs has no execution semantics.
        for pc, opcode, e, mx, dp, db in sorted(registers):
            capture['states'].append(dict(pc=pc, opcode=opcode, emulation=e, status=mx,
                                          status_mask=48, dp=dp, db=db))
        for pc, offset, target in sorted(writes):
            capture['events'].append(dict(processor='65c816', pc=pc if pc >= 0 else None,
                                          access='transfer', space='vram', target=target, offset=offset,
                                          length=1, bytes=rom[offset:offset+1].hex()))
    return expected, states, pairs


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


def audit_assets(project, assets, payload, metrics):
    """Optional external evidence. Never import labels or change candidate status."""
    root = project / 'corpus' / 'analysis'
    inventory = root / 'asset-inventory.tsv'
    coverage = root / 'asset-rom-coverage.tsv'
    if not inventory.is_file() or not coverage.is_file():
        return
    known = set()
    with inventory.open() as stream:
        for row in csv.DictReader(stream, delimiter='\t'):
            try:
                p, n = int(row['rom_offset'], 16), int(row['source_bytes'])
            except ValueError:
                continue
            if n > 0 and 0 <= p <= len(payload) - n:
                known.add((p, n))
    mapped = bytearray(len(payload))
    with coverage.open() as stream:
        for row in csv.DictReader(stream, delimiter='\t'):
            start, end = int(row['start'], 16), int(row['end_exclusive'], 16)
            require(0 <= start <= end <= len(mapped), 'invalid reference coverage')
            if row['source_type'] == 'data':
                mapped[start:end] = b'\1' * (end - start)
    # An identical byte sequence in a snapshot is corroboration only. Do
    # not infer a codec, layer, or DMA provenance from a substring match.
    corpus = project / 'corpus'
    proof = []
    for space, size in [('vram', 65536), ('oam', 544), ('cgram', 512)]:
        for path in sorted(corpus.rglob(f'proof-{space}.bin'))[:64]:
            if path.is_file() and not path.is_symlink() and path.stat().st_size == size:
                proof.append(path.read_bytes())
    streams = set()
    for path in sorted(corpus.rglob('decompress.tsv'))[:64]:
        if path.is_symlink() or path.stat().st_size > 8 * 1024 * 1024:
            continue
        with path.open() as stream:
            for row in csv.DictReader(stream, delimiter='\t'):
                if row.get('start_cycle') and row.get('rom_offset'):
                    streams.add(int(row['rom_offset'], 16))
    metrics['snapshot_ranges_checked'] += 0
    metrics['snapshot_range_matches'] += 0
    metrics['reference_extents'] += len(known)
    metrics['capture_stream_starts'] += len(streams)
    metrics['memory_snapshots'] += len(proof)
    metrics['identified_stream_starts'] += len(streams.intersection(a['offset'] for a in assets))
    for a in assets:
        p, n = a['offset'], a['length']
        if n >= 16 and len(set(payload[p:p+n])) >= 4:
            metrics['snapshot_ranges_checked'] += 1
            metrics['snapshot_range_matches'] += any(payload[p:p+n] in image for image in proof)
        metrics['reference_checked'] += 1
        metrics['reference_data_ranges'] += all(mapped[p:p+n])
    extents = {(a['offset'], a['length']) for a in assets}
    parents = [a for a in assets if a['kind'] == 'records']
    records = {(a['offset'] + i * a['params']['width'], a['params']['width'])
               for a in parents for i in range(a['record_count'])}
    metrics['reference_exact_extents'] += len(known & extents)
    metrics['reference_parent_matches'] += len(known.intersection(
        (a['offset'], a['length']) for a in parents))
    metrics['reference_records_checked'] += len(records)
    metrics['reference_record_matches'] += len(known & records)


def replay(cli, root, tmp, ref, save_trace, snapshots, pseudocode, assets, save_capture=None):
    elapsed = Counter()
    discovery = Counter()
    reasons = Counter()

    def run(*args):
        start = time.perf_counter()
        out = subprocess.run([cli, *args], cwd=tmp, capture_output=True, text=True)
        elapsed[args[0]] += time.perf_counter() - start
        require(out.returncode == 0, f'{args[0]} failed')
        return json.loads(out.stdout)

    metrics = Counter()
    data = Counter()

    def catalog(saved, payload, check_reference=False):
        view = saved['binary_id']
        coverage = run('snes-data', view, '--limit', '1')['coverage']
        require(sum(coverage['by_kind'].values()) == len(payload) == coverage['bytes'],
                'physical byte totals differ')
        data.update(coverage['by_kind'])
        for name in ('shared_bytes', 'conflict_bytes', 'assets', 'transfers', 'catalog_limited'):
            data[name] += coverage[name]
        with TemporaryDirectory(dir=tmp) as work:
            out = Path(work) / 'assets'
            result = run('snes-extract', view, '--output', out)
            manifest = json.loads((out / 'manifest.json').read_bytes())
            require(json.loads((out / 'coverage.json').read_bytes()) == coverage,
                    'export coverage differs')
            require(manifest['binary_id'] == view and (out / 'index.html').is_file(),
                    'missing gallery or wrong recipe')
            rows = manifest['assets']
            require(result['assets'] == len(rows), 'export count differs')
            data['previews'] += result['previews']
            data['diagnostics'] += result['diagnostics']
            keys = {a['key'] for a in rows}
            require(len(keys) == len(rows), 'duplicate key')
            for a in rows:
                require(a['evidence'] != 'candidate' and not a['conflict'],
                        'unconfirmed asset exported')
                start = a['offset']
                end = start + a['length']
                require(0 <= start < end <= len(payload), 'bad asset extent')
                if a['kind'] == 'records':
                    index = json.loads((out / a['files']['json']).read_bytes())
                    width = a['params']['width']
                    count = a['record_count']
                    require(index['count'] == len(index['records']) == count
                            and index['width'] == width and width * count == a['length'],
                            'record layout differs')
                    for i, row in enumerate(index['records']):
                        require(row['index'] == i and row['length'] == width
                                and row['raw_offset'] == i * width
                                and row['offset'] == start + i * width
                                and row['file_offset'] == a['file_offset'] + i * width,
                                'record index differs')
                    data['record_tables'] += 1
                    data['records'] += count
                for ext, file in a['files'].items():
                    path = out / file
                    require(path.resolve().is_relative_to(out) and path.is_file(),
                            'missing or external preview')
                    if ext == 'raw':
                        require(path.read_bytes() == payload[start:end], 'raw range differs')
                    elif ext == 'wav':
                        with wave.open(str(path), 'rb') as wav:
                            require(wav.getnframes() == a['decoded']['audio']['samples'],
                                    'incorrect sample count')
                    elif ext == 'png':
                        require(path.read_bytes().startswith(b'\x89PNG\r\n\x1a\n'), 'bad PNG')
                data['verified_ranges'] += 1
                data[a['evidence'] + '_ranges'] += 1
                data['unresolved_dependencies'] += sum(
                    bool(a['params'].get(k)) and a['params'][k] not in keys
                    for k in ('tiles', 'palette'))
            if check_reference:
                audit_assets(ref[1], rows, payload, data)
                candidates = run('snes-assets', view, '--evidence', 'candidate',
                                 '--kind', 'records', '--limit', '1')
                data['reference_candidate_tables'] += candidates['total']


    def sample(saved):
        if not pseudocode:
            return
        for name in ('instructions', 'native_status_pulls', 'known_widths_after_pull'):
            discovery[name] += saved['coverage'].get(name, 0)
        for key in ('binary_id', 'superfx_binary_id', 'sa1_binary_id'):
            view = saved.get(key)
            if not view:
                continue
            candidates = run('snes-candidates', view, '--limit', '256')
            reasons.update(c['reason'] for c in candidates['candidates'])
            discovery['candidates_omitted'] += candidates['total'] - len(candidates['candidates'])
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
                if counts['rendered_opaque']:
                    cursor = 0
                    while cursor is not None:
                        diagnostics = run('read-decompilation-diagnostics', view, pc,
                                          pin['artifact_id'], '--offset', str(cursor))
                        for gap in diagnostics['unknowns']:
                            reason = gap['reason']
                            if 'ambiguous register width' in reason:
                                metrics['width_gaps'] += 1
                                if 'unknown status byte after PLP' in reason:
                                    metrics['width_gaps_after_pull'] += 1
                        cursor = diagnostics['next_offset']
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
        if family == 'SA-1' or pseudocode or assets:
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
        if assets:
            catalog(saved, rom)
        static, summary = build(path, rom, prefix)
        rebuilt[family] += 1
        digest = hashlib.sha256(rom).digest()
        boundaries = hashlib.sha256(json.dumps(static).encode()).digest()
        require(payloads.setdefault(digest, boundaries) == boundaries, 'copier boundary drift')
        if not ref or path.resolve() != selected:
            continue
        trace = tmp / 'states.tsv'
        capture = None
        if save_capture or assets:
            capture = dict(version=2, binary_id=run('snes-analyze', path)['parent_binary_id'],
                           events=[], states=[], streams=[])
        expected, states, pairs = reference(project, rom, trace, len(rom) // summary['banks'], capture)
        traced, evidence = build(path, rom, prefix, trace)
        if pseudocode or assets:
            saved = run('snes-analyze', path, '--trace', trace)
            sample(saved)
            if assets:
                catalog(saved, rom, True)
        require(evidence['observed_states'] == len(states), 'wrong number of CPU states')
        observed = {r[0] for r in states}
        require(evidence['observed_starts'] == len(observed), 'wrong number of observed starts')
        require(observed <= traced.keys(), 'missing observed instructions')
        def transfers(mode, result, count):
            stats = result['indirect']
            require(stats['observed_pairs'] == count, 'observed indirect transfer count differs')
            require(stats['pairs'] == count + stats['pointer_pairs'] - stats['corroborated_pairs'],
                    'indirect transfer accounting differs')
            print(mode, 'indirect', json.dumps(stats, sort_keys=True))

        transfers('static', summary, 0)
        transfers('traced', evidence, len(pairs))
        for mode, starts in [('static', static), ('traced', traced)]:
            correct = sum(expected.get(pos) == size for pos, size in starts.items())
            print(f'{mode} precision {correct / len(starts):.2%}, recall {correct / len(expected):.2%}, '
                  f'{correct} of {len(expected)} starts')
            require(correct == len(starts), f'{mode} boundaries differ from listing')
        if capture and any(capture[k] for k in ('events', 'states', 'streams')):
            source = tmp / 'capture.json'
            source.write_text(json.dumps(capture, separators=(',', ':')))
            observed_view = run('snes-analyze', path, '--trace', trace, '--capture', source)
            require(observed_view['capture_events'] == sum(len(capture[k]) for k in
                    ('events', 'states', 'streams')), 'missing selected capture events')
            assisted, selected_summary = build(observed_view['binary_id'], rom, prefix)
            transfers('capture', selected_summary, len(pairs))
            require(all(expected.get(p) == n for p, n in assisted.items()), 'capture boundaries differ')
            require(observed <= assisted.keys(), 'capture dropped observed starts')
            streams = {s['offset'] for s in capture['streams']}
            if streams:
                cursor = 0
                markers = set()
                while cursor is not None:
                    page = run('snes-assets', observed_view['binary_id'], '--evidence', 'candidate',
                               '--offset', str(cursor), '--limit', '256')
                    markers.update(a['offset'] for a in page['assets'] if a['length'] is None)
                    cursor = page['next_offset']
                require(streams == markers, 'missing or unexpected stream starts')
            print('capture', json.dumps(dict(instructions=len(assisted), states=len(capture['states']),
                  verified_video_bytes=len({e['offset'] for e in capture['events']}),
                  stream_starts=len(streams)), sort_keys=True))
            if save_capture:
                require(not any(save_capture.resolve().is_relative_to(d) for d in (root, project)),
                        'save capture outside the input and reference directories')
                with save_capture.open('xb') as out:
                    out.write(source.read_bytes())
        elif save_capture:
            raise ValueError('no capture events available')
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
            if assets:
                catalog(saved, path.read_bytes()[256:65792])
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

    if assets:
        print('assets', json.dumps(data, sort_keys=True))
    if pseudocode:
        require(metrics, 'no eligible pseudocode samples')
        print('discovery', json.dumps(discovery, sort_keys=True))
        print('candidate reasons', json.dumps(reasons, sort_keys=True))
        print('pseudocode', json.dumps(metrics, sort_keys=True))
    print('CLI seconds', json.dumps({k: round(v, 2) for k, v in elapsed.items()}, sort_keys=True))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('cli', type=Path)
    parser.add_argument('snes_directory', type=Path)
    parser.add_argument('--snapshots', type=Path, help='also replay a local SPC directory')
    parser.add_argument('--reference', type=Path, nargs=2, metavar=('INPUT', 'PROJECT'))
    parser.add_argument('--save-capture', type=Path, help='keep normalized observations in a new JSON file')
    parser.add_argument('--save-trace', type=Path, help='keep normalized states at a new TSV path')
    parser.add_argument('--pseudocode', type=int, default=0, metavar='N',
                        help='sample up to N eligible routines per view (1..32)')
    parser.add_argument('--assets', action='store_true', help='audit physical coverage and exported ranges')
    args = parser.parse_args()
    if not 0 <= args.pseudocode <= 32:
        parser.error('pseudocode sample must be between 0 and 32')
    if (args.save_trace or args.save_capture) and not args.reference:
        parser.error('--save-trace and --save-capture require --reference')
    with TemporaryDirectory(prefix='zword-snes-') as tmp:
        replay(args.cli.resolve(), args.snes_directory.resolve(), Path(tmp), args.reference, args.save_trace, args.snapshots, args.pseudocode, args.assets, args.save_capture)
