# SPDX-License-Identifier: GPL-3.0-or-later
"""Synthetic offline tests only: none supplies AMD execution evidence."""
import contextlib
import copy
import io
import json
from pathlib import Path
import tempfile
import unittest
import horizontal_images as h


def fixture():
    # Explicit independently constructed data and payloads, not candidate-model output.
    raw = [[0x10000000 + (m << 20) + (y << 10) + x
            for y in range(max(1, 32 >> m)) for x in range(max(1, 256 >> m))]
           for m in range(9)]
    specs = [('LOAD_BY2', '081108f100100000', 2, [0]),
             ('LOAD_BY4', '08110cf100100000', 4, [0]),
             ('LOAD_MIP_BY2', '081128f100100000', 2, [0, 2]),
             ('LOAD_MIP_BY4', '08112cf100100000', 4, [0, 2]),
             ('STORE_BY2', '081148f100100000', 2, [0])]
    controls = [dict(id='loads', before=copy.deepcopy(raw), ordinary_load=copy.deepcopy(raw))]
    records = []
    for name, hexbytes, n, mips in specs:
        for mip in mips:
            for x in range(4, 12):
                index = len(records); store = name.startswith('STORE')
                initial = [(0xa0000000 if store else 0xd0000000) + index*256+r
                           for r in range(16, 32)]
                record = dict(id=f'{name}-m{mip}-x{x}', instruction=list(bytes.fromhex(hexbytes)),
                              control='loads', registers=initial[:], registers_before=initial[:],
                              vaddr=[x, 2]+([mip] if '_MIP_' in name else []), kernel_sha256='0'*64)
                if store:
                    record['control'] = record['id']
                    controls.append(dict(id=record['id'], before=copy.deepcopy(raw), ordinary_load=copy.deepcopy(raw)))
                    record['after'] = copy.deepcopy(raw)
                    record['after'][0][2*256+x:2*256+x+2] = initial[:2]
                else:
                    record['registers'][:n] = [0x10000000+(mip<<20)+(2<<10)+x+j for j in range(n)]
                records.append(record)
    return dict(schema='horizontal-images-v1', device=dict(gfx='gfx1030', driver='synthetic-test', runner='not-hardware', run_id='synthetic-1', completion_method='synthetic fixture; no execution'),
                resource=copy.deepcopy(h.RESOURCE), descriptor=[0]*8, controls=controls, cases=records)


class ResearchTests(unittest.TestCase):
    def test_plan_bytes_and_complete_matrix(self):
        p = h.plan(); self.assertEqual(p['status'], 'not_run'); self.assertEqual(len(p['cases']), 56)
        wanted = {'LOAD_BY2': '081108f100100000', 'LOAD_BY4': '08110cf100100000',
                  'LOAD_MIP_BY2': '081128f100100000', 'LOAD_MIP_BY4': '08112cf100100000',
                  'STORE_BY2': '081148f100100000'}
        for c in p['cases']:
            self.assertEqual(bytes(c['instruction']).hex(), wanted[c['form']])
            self.assertEqual(c['vaddr'], [c['x'], 2]+([c['mip']] if '_MIP_' in c['form'] else []))
        tags = [v for level in p['initial_image'] for v in level]
        self.assertEqual(len(tags), len(set(tags)))
        self.assertEqual(len(tags), 10927)
        self.assertIs(p['prerequisites']['one_active_lane'], True)
        self.assertIn('restore the complete tagged mip chain', p['prerequisites']['isolation'])
        self.assertEqual(p['primary_source']['rdna2_xml_sha256'],
                         'd671ecbc36543674ab59e9b2feffd56718fd2137e7ad913c314f2e2508b9f4f7')
        self.assertEqual(p['primary_source']['url'],
                         'https://gpuopen.com/machine-readable-isa/')
        self.assertEqual(p['primary_source']['latest_url'],
                         'https://gpuopen.com/download/machine-readable-isa/latest/')

    def test_explicit_sequential_answers(self):
        result = h.analyze(fixture()); self.assertEqual(result['status'], 'hypothesis_match')
        self.assertEqual(result['observations'][0]['changed_registers'], [
            dict(register=16, value=0x10000804, coordinate=[0, 2, 4]),
            dict(register=17, value=0x10000805, coordinate=[0, 2, 5])])
        for form in result['forms']:
            self.assertEqual(form['status'], 'hypothesis_match')
            self.assertEqual(form['candidates'][0]['anchor'], 'sequential')
        self.assertIn('self-reported', result['limitation'])
        self.assertEqual(result['observations'][-1]['store_changes'][0]['source_register'], 16)

    def test_scaled_reverse_and_aligned_permutations(self):
        capture = fixture()
        for r in capture['cases']:
            if r['id'].startswith('LOAD_BY4-'):
                x = int(r['id'].split('-x')[1])
                r['registers'][:4] = [0x10000800+4*x+j for j in [3, 2, 1, 0]]
            if r['id'].startswith('LOAD_BY2-'):
                x = int(r['id'].split('-x')[1])
                r['registers'][:2] = [0x10000800+(x//2)*2+j for j in [1, 0]]
        result = h.analyze(capture)
        self.assertEqual(result['forms'][0]['candidates'], [dict(anchor='aligned', permutation=[1, 0])])
        self.assertEqual(result['forms'][1]['candidates'], [dict(anchor='scaled', permutation=[3, 2, 1, 0])])

    def test_wrong_mip_unknown_data_and_nonstandard_span(self):
        for change in ['mip', 'unknown', 'span']:
            capture = fixture(); r = capture['cases'][0]
            if change == 'mip': r['registers'][0] = 0x10200804
            elif change == 'unknown': r['registers'][0] = 0xeeeeeeee
            else: r['registers'][2] = 0x10000806
            result = h.analyze(capture)
            self.assertEqual(result['status'], 'unrecognized')
            self.assertEqual(len(result['observations'][0]['changed_registers']), 3 if change == 'span' else 2)

    def test_store_reversed_and_cross_mip_inconsistency(self):
        capture = fixture()
        for record in capture['cases']:
            if record['id'].startswith('STORE_BY2-'):
                x = record['vaddr'][0]
                record['after'][0][512+x:514+x] = record['registers_before'][1::-1]
        result = h.analyze(capture)
        self.assertEqual(result['forms'][-1]['candidates'], [dict(anchor='sequential', permutation=[1, 0])])
        for record in capture['cases']:
            if record['id'].startswith('LOAD_MIP_BY2-m2-'):
                record['registers'][:2] = record['registers'][1::-1]
        self.assertEqual(h.analyze(capture)['forms'][2]['status'], 'unrecognized')

    def test_bad_store_observed_not_hidden(self):
        capture = fixture(); capture['cases'][-1]['after'][2][0] = 0xeeeeeeee
        result = h.analyze(capture)
        self.assertEqual(result['forms'][-1]['status'], 'unrecognized')
        self.assertIsNone(result['observations'][-1]['store_changes'][-1]['source_register'])

    def test_other_sentinel_is_retained_as_unrecognized_observation(self):
        capture = fixture()
        capture['cases'][0]['registers'][0] = 0xd0000011
        result = h.analyze(capture)
        self.assertEqual(result['status'], 'unrecognized')
        self.assertEqual(result['forms'][0]['status'], 'unrecognized')
        self.assertEqual(result['observations'][0]['changed_registers'][0],
                         dict(register=16, value=0xd0000011, coordinate=None,
                              sentinel_collision=True))

    def test_strict_corruptions(self):
        mutations = [
            lambda c: c['cases'].pop(),
            lambda c: c['cases'].__setitem__(1, c['cases'][0]),
            lambda c: c['cases'][0]['instruction'].__setitem__(2, 0),
            lambda c: c['cases'][0]['instruction'].__setitem__(0, True),
            lambda c: c['cases'][0]['registers'].__setitem__(0, False),
            lambda c: c['cases'][0]['registers'].__setitem__(0, 2**32),
            lambda c: c['descriptor'].__setitem__(0, -1),
            lambda c: c['resource'].__setitem__('unrm', True),
            lambda c: c['controls'][0]['before'][0].__setitem__(0, 7),
            lambda c: c['controls'][0]['ordinary_load'][2].__setitem__(0, 7),
            lambda c: c['cases'][-1].__setitem__('control', 'loads'),
            lambda c: c['cases'][0].__setitem__('extra', 0),
            lambda c: c['device'].__setitem__('gfx', 'gfx1100'),
            lambda c: c['device'].__setitem__('driver', ''),
            lambda c: c['controls'].append(c['controls'][0]),
            lambda c: c['cases'][0]['vaddr'].__setitem__(0, 5),
            lambda c: c['cases'][0]['registers_before'].__setitem__(0, 0),
            lambda c: c['cases'][0].__setitem__('kernel_sha256', 'x'*64),
            lambda c: c['device'].__setitem__('completion_method', ''),
            lambda c: c['cases'][0].__setitem__('control', []),
            lambda c: c['controls'][0].__setitem__('id', []),
            lambda c: c['cases'][0].__setitem__('id', []),
            lambda c: c.__setitem__('controls', c['controls']*7),
        ]
        for mutation in mutations:
            with self.subTest(mutation=mutations.index(mutation)):
                c = copy.deepcopy(fixture()); mutation(c)
                with self.assertRaises(ValueError): h.analyze(c)

    def test_json_and_cli_fail_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/'capture.json'; out = Path(directory)/'result.json'
            for contents in ['', 'null', '{}', '{"schema":1,"schema":2}', '{"x":NaN}', '[true]']:
                path.write_text(contents)
                with contextlib.redirect_stdout(io.StringIO()) as stdout:
                    self.assertEqual(h.main(['analyze', str(path)]), 2)
                self.assertIn(json.loads(stdout.getvalue())['status'], ['not_run', 'invalid'])
            path.write_text(json.dumps(fixture()))
            self.assertEqual(h.main(['analyze', str(path), '--output', str(out)]), 0)
            unknown = fixture(); unknown['cases'][0]['registers'][0] = 0xeeeeeeee
            path.write_text(json.dumps(unknown))
            with contextlib.redirect_stdout(io.StringIO()) as stdout:
                self.assertEqual(h.main(['analyze', str(path)]), 2)
            self.assertEqual(json.loads(stdout.getvalue())['status'], 'unrecognized')
            original = out.read_bytes()
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(h.main(['plan', '--output', str(out)]), 2)
            self.assertEqual(out.read_bytes(), original)
            with path.open('wb') as stream: stream.truncate(h.MAX_CAPTURE_BYTES+1)
            with self.assertRaisesRegex(ValueError, '32MiB'): h.load_capture(path)


if __name__ == '__main__':
    unittest.main()
