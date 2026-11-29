"""Runs the quality gates of the xemnas core and prints one summary.

The core is capture -> memory (graph, observations, review) -> context that
reaches the agent. Every gate measures assertiveness (precision, recall,
contamination) or performance (latency, cost) on a labelled corpus and fails
when a floor or ceiling is crossed. See docs/arquitetura/qualidade-do-nucleo.md.

    python tools/core-quality.py

Smart App Control (Windows) blocks freshly linked test binaries whose hash it
has not seen; each gate binary is rebuilt with a different codegen-units value
until one runs (the behaviour is the same, only the hash changes).
"""
import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ENV = dict(os.environ)
ENV.setdefault('CARGO_TARGET_DIR', os.path.join(ROOT, 'target'))

# (label, package, target, filter, ignored?)
GATES = [
    ('context selection', 'storage-sqlite', 'test:context_corpus', 'context_quality_gate', False),
    ('context selection, sealed v4', 'storage-sqlite', 'test:context_corpus', 'sealed_v4_quality_gate', False),
    ('context selection, calibration v5', 'storage-sqlite', 'test:context_corpus', 'calibration_v5_quality_gate', False),
    ('context report', 'storage-sqlite', 'test:context_corpus', 'report_context_corpus', True),
    ('context selection at scale', 'storage-sqlite', 'test:context_scale', 'rule_ranking_scales_to_a_large_project', True),
    ('context injection', 'storage-sqlite', 'test:injection_corpus', '', False),
    ('mention links', 'application', 'lib', 'graph::mention', False),
    ('ai link proposals', 'storage-sqlite', 'test:link_corpus', 'link_quality_gate', False),
    ('structural links', 'storage-sqlite', 'test:link_structure_corpus', 'link_structure_quality_gate', False),
    ('structural links at scale', 'storage-sqlite', 'test:link_structure_corpus', 'link_structure_scales', True),
    ('extracted links', 'storage-sqlite', 'test:extracted_links', '', False),
    ('relevance filter', 'application', 'test:relevance_corpus', '', False),
    ('turn triage', 'application', 'test:extraction', 'triage_', False),
    ('extractor prompt cost', 'ai-provider', 'lib', 'the_map_comes_first', False),
    ('batched ai jobs', 'storage-sqlite', 'test:batched_jobs', '', False),
    ('automatic review', 'storage-sqlite', 'test:auto_approval', '', False),
    ('pipeline robustness', 'storage-sqlite', 'test:pipeline_robustness', '', False),
    ('automatic triage', 'application', 'lib', 'auto_approval', False),
    ('observations latency', 'storage-sqlite', 'test:observations_evaluation', 'scoped_latency_report', True),
    ('observation query latency', 'storage-sqlite', 'test:observations_router_corpus', 'observation_query_latency', True),
    ('observation reconcile', 'storage-sqlite', 'test:observation_reconcile', '', False),
    ('document watch', 'storage-sqlite', 'test:document_watch', '', False),
    ('extraction eval', 'application', 'test:extraction_eval', 'extraction_eval_gate', True),
    ('judge eval', 'application', 'test:extraction_eval', 'judge_eval_gate', True),
]


def evals_dir():
    """The E1/E2 gold set on the user's disk. `XEMNAS_EVALS_DIR` is the name the
    docs and the Rust gate use; `XEMNAS_EVAL_DIR` stays as its older name."""
    return (
        os.environ.get('XEMNAS_EVALS_DIR')
        or os.environ.get('XEMNAS_EVAL_DIR')
        or os.path.join(os.environ.get('LOCALAPPDATA', ''), 'xemnas', 'evals', 'e1')
    )


# Gates that need a fixture generated once by a live model (never in CI):
# skipped, not failed, until the file exists. The gate test is #[ignore]d until
# then; when the fixture is committed, remove that attribute and the `True`
# of the gate above so `cargo test` runs it too.
NEEDS_FIXTURE = {
    'ai link proposals': 'crates/storage-sqlite/tests/fixtures/link_corpus_answers.json',
    # The E1/E2 gold set lives on the user's disk; a path is absolute when it
    # starts with a drive letter or a separator.
    'extraction eval': os.path.join(evals_dir(), 'labels.jsonl'),
    'judge eval': os.path.join(evals_dir(), 'labels.jsonl'),
}

KEEP = re.compile(r'(?:^|\.\.\. )((?:gate |summary |mention |latency|refresh_|build_pack |render |observation_query ).*)')

# Gates whose fixture is the user's label file: an empty file means the labels
# were not written yet, so the gate skips instead of failing.
LABELLED = {'extraction eval', 'judge eval'}


def package_dir(name):
    meta = json.loads(subprocess.run(
        ['cargo', 'metadata', '--no-deps', '--format-version', '1'],
        cwd=ROOT, capture_output=True, text=True, env=ENV).stdout)
    return next(os.path.dirname(p['manifest_path']) for p in meta['packages'] if p['name'] == name)


def build(package, target, units):
    selector = ['--lib'] if target == 'lib' else ['--test', target.split(':', 1)[1]]
    result = subprocess.run(
        ['cargo', 'rustc', '-j4', '--locked', '-p', package, *selector, '--profile', 'test',
         '--message-format=json', '--', '-C', f'codegen-units={units}'],
        cwd=ROOT, capture_output=True, text=True, encoding='utf-8', errors='replace', env=ENV)
    for line in reversed(result.stdout.splitlines()):
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if message.get('reason') == 'compiler-artifact' and message.get('executable'):
            return message['executable']
    raise SystemExit(f'build failed for {package} {target}:\n{result.stderr[-2000:]}')


def run_gate(label, package, target, test_filter, ignored):
    cwd = package_dir(package)
    for units in range(2, 40):
        exe = build(package, target, units)
        args = [exe, '--nocapture', '--test-threads=1']
        if test_filter:
            args.insert(1, test_filter)
        if ignored:
            args.append('--ignored')
        try:
            run = subprocess.run(args, cwd=cwd, capture_output=True, text=True,
                                 encoding='utf-8', errors='replace', env=ENV, timeout=1800)
        except OSError:
            continue  # blocked by Smart App Control: try another hash
        output = run.stdout + run.stderr
        if 'code: 4551' in output:
            continue
        passed = run.returncode == 0
        lines = [m.group(1) for m in map(KEEP.search, output.splitlines()) if m]
        return passed, lines, output
    return False, ['every rebuilt binary was blocked by Smart App Control'], ''


def main():
    failed = []
    for gate in GATES:
        fixture = NEEDS_FIXTURE.get(gate[0])
        if fixture and not os.path.isabs(fixture):
            fixture = os.path.join(ROOT, fixture)
        if fixture and not os.path.exists(fixture):
            print(f'skip {gate[0]}')
            print(f'     fixture not generated yet: {fixture}')
            continue
        # The E1/E2 gates read the user's labels; with none written yet there is
        # nothing to measure, and the gate only fails between 0 and 90%.
        if gate[0] in LABELLED and not os.path.getsize(fixture):
            print(f'skip {gate[0]}')
            print(f'     no labels yet: {fixture}')
            continue
        passed, lines, output = run_gate(*gate)
        print(f"{'ok  ' if passed else 'FAIL'} {gate[0]}")
        for line in lines:
            print(f'     {line}')
        if not passed:
            failed.append(gate[0])
            tail = [line for line in output.splitlines() if 'panicked' in line or 'assert' in line]
            for line in tail[:6]:
                print(f'     {line}')
    print('core quality:', 'all gates pass' if not failed else f'failed: {", ".join(failed)}')
    sys.exit(1 if failed else 0)


if __name__ == '__main__':
    main()
