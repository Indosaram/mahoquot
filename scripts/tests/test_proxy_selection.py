import os
from pathlib import Path
import shutil
import signal
import sys
import subprocess
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]


def run_fixture(args, *, timeout=60, check=False, **kwargs):
    process = subprocess.Popen(args, start_new_session=True, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True, **kwargs)
    try:
        try:
            stdout, stderr = process.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                # macOS returns EPERM for an already-reaped (zombie) process
                # group, exactly as the Rust supervisor's stop_process_tree does.
                pass  # The group exited between the deadline and cleanup.
            stdout, stderr = process.communicate(timeout=5)
            raise AssertionError(
                f'Fixture timed out after {timeout}s: {args!r}\n'
                f'stdout:\n{stdout}\nstderr:\n{stderr}'
            ) from None
        result = subprocess.CompletedProcess(args, process.returncode, stdout, stderr)
        if check:
            result.check_returncode()
        return result
    finally:
        # Popen.__exit__ waits without a deadline, including after a failed drain.
        if process.poll() is None:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        try:
            process.wait(timeout=5)
        finally:
            assert process.stdout is not None and process.stderr is not None
            process.stdout.close()
            process.stderr.close()


def write_gateway(directory, label):
    (directory / 'src').mkdir(parents=True)
    (directory / 'Cargo.toml').write_text(
        '[package]\nname="mahoquot-gateway"\nversion="0.1.0"\nedition="2021"\n')
    (directory / 'src/main.rs').write_text(f'fn main() {{ println!("{label}"); }}')


class ProxySelectionTests(unittest.TestCase):
    def test_timeout_reports_output_and_reaps_owned_process(self):
        communicate = subprocess.Popen.communicate
        owned = []
        deadlines = []

        def deadline(process, *args, **kwargs):
            deadlines.append(kwargs.get('timeout'))
            if not owned:
                owned.append(process)
                # Inject the deadline; no wall-clock race is needed to exercise cleanup.
                raise subprocess.TimeoutExpired(process.args, 60)
            return communicate(process, *args, **kwargs)

        with patch.object(subprocess.Popen, 'communicate', deadline):
            with self.assertRaisesRegex(AssertionError, 'stdout:[\\s\\S]*stderr:'):
                run_fixture([sys.executable, '-c', 'import signal; signal.pause()'])
        self.assertEqual(deadlines, [60, 5])
        self.assertIsNotNone(owned[0].returncode)
        with self.assertRaises(ProcessLookupError):
            os.kill(owned[0].pid, 0)

    def test_cleanup_drain_timeout_still_reaps_and_closes_pipes(self):
        owned = []
        deadlines = []

        def deadline(process, *args, **kwargs):
            owned.append(process)
            deadlines.append(kwargs.get('timeout'))
            raise subprocess.TimeoutExpired(process.args, kwargs['timeout'])

        with patch.object(subprocess.Popen, 'communicate', deadline):
            with self.assertRaises(subprocess.TimeoutExpired) as error:
                run_fixture([sys.executable, '-c', 'import signal; signal.pause()'])
        self.assertEqual(error.exception.timeout, 5)
        self.assertEqual(deadlines, [60, 5])
        process = owned[0]
        self.assertIsNotNone(process.returncode)
        self.assertTrue(process.stdout.closed)
        self.assertTrue(process.stderr.closed)
        with self.assertRaises(ProcessLookupError):
            os.kill(process.pid, 0)

    def test_setup_and_build_select_the_same_gateway_sources(self):
        with tempfile.TemporaryDirectory(prefix='mahoquot-selection-') as temporary:
            base = Path(temporary).resolve()
            root = base / 'repository'
            (root / 'scripts').mkdir(parents=True)
            shutil.copy2(ROOT / 'scripts/setup-gateway.sh', root / 'scripts/setup-gateway.sh')
            write_gateway(root, 'repository')
            manifest = root / 'crates/monitor-ui'
            manifest.mkdir(parents=True)
            source = (ROOT / 'crates/monitor-ui/build.rs').read_text()
            harness = base / 'harness.rs'
            harness.write_text('use std::path::{Path, PathBuf};\nuse std::process::Command;\n'
                               'const GATEWAY_SIDECAR: &str = "mahoquot-gateway";\n' +
                               source[source.index('fn resolve_proxy_dir'):] + '\nfn main() {\n'
                               'let root = PathBuf::from(std::env::args().nth(1).unwrap());\n'
                               'let selected = resolve_proxy_dir(&root).unwrap();\n'
                               'println!("SELECTED={}", selected.display());\n'
                               'stage_bundle_sidecar(Some(&selected));\n'
                               'sync_dev_gateway();\n}\n')
            run_fixture(['rustc', '--edition=2021', str(harness), '-o', str(base / 'harness')], check=True)
            if sys.platform == 'darwin':
                run_fixture(['codesign', '--force', '--sign', '-', str(base / 'harness')], check=True)
            host = run_fixture(['rustc', '-vV'], check=True).stdout.split('host: ')[1].splitlines()[0]
            for name in ['override']:
                write_gateway(base / name, name)
            env = {k: v for k, v in os.environ.items() if not k.startswith(('CARGO_', 'MAHOQUOT_'))}
            env.update(CARGO_BUILD_JOBS='2', CARGO_MANIFEST_DIR=str(manifest), TARGET=host, HOST=host, PROFILE='release')
            env.update(CARGO_NET_OFFLINE='true', BUN_INSTALL_AUTO='disable')
            output = base / 'desktop-output' / host / 'release'
            out_dir = output / 'build/fixture/out'
            out_dir.mkdir(parents=True)
            env['OUT_DIR'] = str(out_dir)
            cases = [('root', None, str(root)),
                     ('absolute', str(base / 'override'), str(base / 'override')),
                     ('relative', '../override', str(base / 'override')),
                     ('invalid-env', '../missing', None),
                     ('empty-env', '', None)]
            for label, override, expected in cases:
                with self.subTest(label=label):
                    current = dict(env)
                    current['CARGO_TARGET_DIR'] = str(base / ('cargo-output-' + label))
                    if override is not None:
                        current['MAHOQUOT_PROXY_DIR'] = override
                    sidecar = manifest / 'gateways' / ('mahoquot-gateway-' + host)
                    sidecar.unlink(missing_ok=True)
                    setup = run_fixture(['bash', str(root / 'scripts/setup-gateway.sh')], cwd=base, env=current)
                    if expected is None:
                        self.assertNotEqual(setup.returncode, 0, setup.stdout)
                    else:
                        self.assertEqual(setup.returncode, 0, setup.stderr)
                        self.assertEqual(run_fixture([str(sidecar)], check=True).stdout.strip(),
                                         Path(expected).name)
                    sidecar.unlink(missing_ok=True)
                    build = run_fixture([str(base / 'harness'), str(root)], cwd=base, env=current)
                    if expected is None:
                        self.assertNotEqual(build.returncode, 0, build.stdout)
                        self.assertFalse(sidecar.exists())
                    else:
                        self.assertEqual(build.returncode, 0, build.stderr)
                        self.assertIn('SELECTED=' + expected, build.stdout)
                        self.assertEqual(run_fixture([str(sidecar)], check=True).stdout.strip(),
                                         Path(expected).name)
                        self.assertEqual(run_fixture([str(output / 'mahoquot-gateway')], check=True).stdout.strip(),
                                         Path(expected).name)
            # Automatic build, not only a previously compiled staging fixture.
            if (root / 'target').exists():
                shutil.rmtree(root / 'target')
            shutil.rmtree(output / 'sidecar-build')
            run_fixture([str(base / 'harness'), str(root)], env=env, check=True)
            self.assertTrue(list((output / 'sidecar-build').glob('*/' + host + '/release/mahoquot-gateway')))


if __name__ == "__main__":
    unittest.main()
