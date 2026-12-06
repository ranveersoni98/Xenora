#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Original offline horizontal-image experiment planner; never executes a GPU."""
import argparse
import itertools
import json
from pathlib import Path
import re
import sys

SCHEMA = 'horizontal-images-v1'
MAX_CAPTURE_BYTES = 32 * 1024 * 1024
FORMS = [('LOAD_BY2', 66, 2), ('LOAD_BY4', 67, 4),
         ('LOAD_MIP_BY2', 74, 2), ('LOAD_MIP_BY4', 75, 4), ('STORE_BY2', 82, 2)]
RESOURCE = dict(format='R32_UINT', selectors=['X', 'Y', 'Z', 'W'],
                width=256, height=32, mip_levels=9, base_mip=0,
                dimension='2D', unrm=1, dmask=1, resource_sgpr=0)
LIMITATION = ('Non-exhaustive hypotheses; a match is not implementation support or '
              'hardware authentication. Captures are self-reported; no AMD run was performed '
              'by this tool. Descriptor words and launch ABI remain runner '
              'evidence, not independently decoded by this tool. No coverage changes.')


def require(condition, message):
    if not condition:
        raise ValueError(message)


def keys(value, names, context):
    require(type(value) is dict and set(value) == set(names), context + ': exact keys required')


def uint(value, maximum=0xffffffff):
    require(type(value) is int and 0 <= value <= maximum, 'unsigned integer required')
    return value


def vector(value, length, maximum=0xffffffff):
    require(type(value) is list and len(value) == length, 'wrong vector length')
    return [uint(v, maximum) for v in value]


def dimensions():
    return [(max(1, 256 >> m), max(1, 32 >> m)) for m in range(9)]


def tag(m, y, x):
    return 0x10000000 | m << 20 | y << 10 | x


def image():
    return [[tag(m, y, x) for y in range(h) for x in range(w)]
            for m, (w, h) in enumerate(dimensions())]


def initial_registers(index, store):
    prefix = 0xa0000000 if store else 0xd0000000
    return [prefix | index << 8 | r for r in range(16, 32)]


def cases():
    result = []
    for name, opcode, count in FORMS:
        for mip in ([0, 2] if '_MIP_' in name else [0]):
            for x in range(4, 12):
                # MIMG: opcode[6:0] in bits24:18; DIM2D=1, DMASK1, UNRM1.
                first = 0xf0001108 | opcode << 18
                second = 16 << 8  # vaddr0, vdata16, srsrc0, no sampler/flags.
                payload = list(first.to_bytes(4, 'little') + second.to_bytes(4, 'little'))
                result.append(dict(id=f'{name}-m{mip}-x{x}', form=name, opcode=opcode,
                                   count_hypothesis=count, mip=mip, x=x, y=2,
                                   instruction=payload, vaddr=[x, 2] + ([mip] if '_MIP_' in name else []),
                                   initial_registers=initial_registers(len(result), name.startswith('STORE'))))
    return result


def plan():
    return dict(schema=SCHEMA, status='not_run', resource=RESOURCE,
                primary_source=dict(url='https://gpuopen.com/machine-readable-isa/',
                    latest_url='https://gpuopen.com/download/machine-readable-isa/latest/',
                    rdna2_xml_sha256='d671ecbc36543674ab59e9b2feffd56718fd2137e7ad913c314f2e2508b9f4f7'),
                prerequisites=dict(one_active_lane=True,
                    isolation='Each case executes in isolation with no external writers or shared aliases; restore the complete tagged mip chain before each store case.'),
                payload_kind='eight-byte instruction only; not a runnable launch shader',
                missing=['validated resource descriptor/launch ABI', 'actual gfx103x execution'],
                capture_registers=list(range(16, 32)), initial_image=image(), cases=cases(),
                ordinary_control_payloads=dict(load='081100f000100000',
                    load_mip='081104f000100000', store='081120f000100000'),
                capture_schema=dict(top=['schema', 'device', 'resource', 'descriptor', 'controls', 'cases'],
                    device=['gfx', 'driver', 'runner', 'run_id', 'completion_method'], control=['id', 'before', 'ordinary_load'],
                    load_case=['id', 'instruction', 'kernel_sha256', 'control', 'vaddr', 'registers_before', 'registers'],
                    store_case=['id', 'instruction', 'kernel_sha256', 'control', 'vaddr', 'registers_before', 'registers', 'after']),
                control_rule='Each store needs its own reset/control record, not shared with any case. Loads may share one control. All controls must be referenced.',
                hypotheses=['sequential x', 'aligned x&~(N-1)', 'scaled N*x', 'all N! permutations'],
                limitation=LIMITATION)


def chain(value):
    require(type(value) is list and len(value) == 9, 'nine mip arrays required')
    return [vector(level, w*h) for level, (w, h) in zip(value, dimensions())]


def text(value):
    require(type(value) is str and 0 < len(value) <= 256 and value.strip() == value,
            'nonempty trimmed text required')
    return value


def canonical_equal(actual, expected):
    # JSON's true == 1 is not acceptable schema equality.
    return json.dumps(actual, sort_keys=True) == json.dumps(expected, sort_keys=True)


def analyze(capture):
    if capture is None:
        return dict(status='not_run', limitation=LIMITATION)
    keys(capture, ['schema', 'device', 'resource', 'descriptor', 'controls', 'cases'], 'capture')
    require(capture['schema'] == SCHEMA, 'schema version')
    keys(capture['device'], ['gfx', 'driver', 'runner', 'run_id', 'completion_method'], 'device')
    require(re.fullmatch(r'gfx103[0-9a-f]', text(capture['device']['gfx'])) is not None, 'gfx103x required')
    for field in ['driver', 'runner', 'run_id', 'completion_method']:
        text(capture['device'][field])
    require(canonical_equal(capture['resource'], RESOURCE), 'resource declaration mismatch')
    vector(capture['descriptor'], 8)
    expected = image()
    require(type(capture['controls']) is list and 1 <= len(capture['controls']) <= 56, 'controls required')
    controls = {}
    for control in capture['controls']:
        keys(control, ['id', 'before', 'ordinary_load'], 'control')
        name = text(control['id'])
        require(name not in controls, 'duplicate control id')
        require(chain(control['before']) == expected, 'stale or corrupt before image')
        require(chain(control['ordinary_load']) == expected, 'ordinary-load control mismatch')
        controls[name] = 0
    specs = {c['id']: c for c in cases()}
    require(type(capture['cases']) is list and len(capture['cases']) == len(specs), 'complete case coverage required')
    records = {}
    for record in capture['cases']:
        require(type(record) is dict and type(record.get('id')) is str, 'case id required')
        name = record['id']
        require(name in specs and name not in records, 'unknown or duplicate case id')
        spec = specs[name]; store = spec['form'].startswith('STORE')
        keys(record, ['id', 'instruction', 'kernel_sha256', 'control', 'vaddr', 'registers_before', 'registers'] + (['after'] if store else []), 'case')
        require(vector(record['instruction'], 8, 255) == spec['instruction'], 'executed instruction mismatch')
        require(re.fullmatch(r'[0-9a-f]{64}', text(record['kernel_sha256'])) is not None, 'kernel SHA256 required')
        require(vector(record['vaddr'], len(spec['vaddr'])) == spec['vaddr'], 'observed vaddr mismatch')
        require(vector(record['registers_before'], 16) == spec['initial_registers'], 'observed register initialization mismatch')
        control = text(record['control'])
        require(control in controls, 'missing control')
        controls[control] += 1
        vector(record['registers'], 16)
        if store:
            chain(record['after'])
        records[name] = record
    require(all(controls.values()), 'unreferenced control')
    for name, record in records.items():
        if specs[name]['form'].startswith('STORE'):
            require(controls[record['control']] == 1, 'store requires unique reset/control')
    inverse = {value: [m, y, x] for m, (w, h) in enumerate(dimensions())
               for y in range(h) for x in range(w) for value in [tag(m, y, x)]}
    all_sentinels = {v for c in specs.values() if not c['form'].startswith('STORE')
                     for v in c['initial_registers']}
    observations = []
    grouped = {name: [] for name, _, _ in FORMS}
    for name, spec in specs.items():
        record = records[name]; store = spec['form'].startswith('STORE')
        changed, unchanged = [], []
        for i, (value, before) in enumerate(zip(record['registers'], spec['initial_registers'])):
            if value == before:
                unchanged.append(i+16)
            else:
                observation = dict(register=i+16, value=value, coordinate=inverse.get(value))
                if value in all_sentinels:
                    observation['sentinel_collision'] = True
                changed.append(observation)
        obs = dict(id=name, changed_registers=changed, unchanged_registers=unchanged)
        if store:
            sources = {v: i+16 for i, v in enumerate(spec['initial_registers'])}
            changes = []
            for m, (before, after) in enumerate(zip(expected, record['after'])):
                w = dimensions()[m][0]
                for i, (a, b) in enumerate(zip(before, after)):
                    if a != b:
                        changes.append(dict(coordinate=[m, i//w, i%w], before=a,
                                            value=b, source_register=sources.get(b)))
            obs['store_changes'] = changes
        observations.append(obs)
        grouped[spec['form']].append((spec, obs))
    summaries = []
    for form, _, n in FORMS:
        matches = []
        for anchor in ['sequential', 'aligned', 'scaled']:
            for permutation in itertools.permutations(range(n)):
                consistent = True
                for spec, obs in grouped[form]:
                    x = spec['x']
                    base = x if anchor == 'sequential' else (x & ~(n-1) if anchor == 'aligned' else n*x)
                    coords = [[spec['mip'], spec['y'], base+p] for p in permutation]
                    if form.startswith('STORE'):
                        actual = sorted((c['coordinate'], c['source_register']) for c in obs['store_changes'])
                        predicted = sorted((coord, 16+i) for i, coord in enumerate(coords))
                        ok = not obs['changed_registers'] and actual == predicted
                    else:
                        actual = [(c['register'], c['coordinate']) for c in obs['changed_registers']]
                        ok = actual == [(16+i, coord) for i, coord in enumerate(coords)]
                    if not ok:
                        consistent = False; break
                if consistent:
                    matches.append(dict(anchor=anchor, permutation=list(permutation)))
        status = 'hypothesis_match' if len(matches) == 1 else ('ambiguous' if matches else 'unrecognized')
        summaries.append(dict(form=form, status=status, candidates=matches))
    status = ('unrecognized' if any(s['status'] == 'unrecognized' for s in summaries)
              else 'ambiguous' if any(s['status'] == 'ambiguous' for s in summaries) else 'hypothesis_match')
    return dict(schema=SCHEMA, status=status, device=capture['device'], forms=summaries,
                observations=observations, limitation=LIMITATION)


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, 'duplicate JSON key')
        result[key] = value
    return result


def load_capture(path):
    require(Path(path).stat().st_size <= MAX_CAPTURE_BYTES, 'capture exceeds 32MiB')
    with Path(path).open('rb') as stream:
        raw = stream.read(MAX_CAPTURE_BYTES + 1)
    require(len(raw) <= MAX_CAPTURE_BYTES, 'capture exceeds 32MiB')
    data = raw.decode('utf-8')
    if not data.strip():
        return None
    def bad_constant(value):
        raise ValueError('nonfinite JSON value: ' + value)
    return json.loads(data, object_pairs_hook=unique_object, parse_constant=bad_constant)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    sub.add_parser('plan', help='emit an unexecuted experiment manifest').add_argument('--output', help='create a new file exclusively; parent directory must exist')
    command = sub.add_parser('analyze', help='classify self-reported raw captures (maximum 32MiB)')
    command.add_argument('capture'); command.add_argument('--output', help='create a new file exclusively; parent directory must exist')
    args = parser.parse_args(argv)
    try:
        result = plan() if args.command == 'plan' else analyze(load_capture(args.capture))
    except (ValueError, OSError, RecursionError) as exc:
        result = dict(status='invalid', error=str(exc), limitation=LIMITATION)
    payload = json.dumps(result, indent=2, allow_nan=False) + '\n'
    try:
        if args.output:
            with open(args.output, 'x', encoding='utf-8') as output:
                output.write(payload)
        else:
            sys.stdout.write(payload)
    except OSError as exc:
        print(str(exc), file=sys.stderr); return 2
    return 0 if result['status'] == 'hypothesis_match' or (args.command == 'plan' and result['status'] == 'not_run') else 2


if __name__ == '__main__':
    sys.exit(main())
