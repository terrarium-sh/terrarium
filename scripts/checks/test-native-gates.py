#!/usr/bin/env python3
"""Exercise native CI admission without requiring a hypervisor."""

from pathlib import Path
import importlib.util
import os
import re
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = (ROOT / '.github/workflows/build.yml').read_text()
linux_workflow_shell_only = unittest.skipUnless(
    sys.platform.startswith('linux'), 'workflow command simulation requires Linux bash and account APIs',
)


def workflow_command(name, workflow=WORKFLOW):
    step = workflow.split(f'      - name: {name}\n', 1)[1]
    block = step.split('        run: |\n', 1)[1]
    lines = []
    for line in block.splitlines():
        if line and not line.startswith('          '):
            break
        lines.append(line[10:])
    return '\n'.join(lines)


class NativeGateTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location('vsock_abi', ROOT / 'scripts/kernel/check-vsock-abi.py')
        cls.vsock_checks = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.vsock_checks)

    def test_current_sources_and_release_step_use_the_fixed_vsock_abi(self):
        self.vsock_checks.check(ROOT)
        self.assertIn('      - name: Check fixed vsock ABI\n', WORKFLOW)
        self.assertIn('        run: python3 -B scripts/kernel/check-vsock-abi.py\n', WORKFLOW)

    def test_frontend_requires_stock_vsock_device_id(self):
        module = self.vsock_checks
        source = 'MmioTransport::new(memory::address_limit(), 19, 1 << 32, QUEUE_SIZE, Vec::new())'
        module.validate_device_id(source)
        for device_id in ('0', '1', '42', '65_535', '65536'):
            with self.subTest(device_id=device_id), self.assertRaises(ValueError):
                module.validate_device_id(source.replace(', 19,', f', {device_id},'))
        module.validate_device_id(source.replace(', ', ',\n    '))
        with self.assertRaises(ValueError):
            module.validate_device_id('')

    def test_guest_configs_require_built_in_stock_vsock(self):
        module = self.vsock_checks
        source = 'CONFIG_VSOCKETS=y\nCONFIG_VIRTIO_VSOCKETS=y\n'
        module.validate_kernel_config(source)
        for invalid in ('', source.replace('CONFIG_VSOCKETS=y\n', ''),
                        source.replace('CONFIG_VIRTIO_VSOCKETS=y', 'CONFIG_VIRTIO_VSOCKETS=m'),
                        source + '# CONFIG_VSOCKETS is not set\n'):
            with self.subTest(source=invalid), self.assertRaises(ValueError):
                module.validate_kernel_config(invalid)

    def test_active_patch_series_is_exact(self):
        module = self.vsock_checks
        patches = dict.fromkeys(module.PATCH_NAMES, '')
        module.validate_patch_series(patches)
        with self.assertRaises(ValueError):
            module.validate_patch_series({**patches, '0003-extra.patch': ''})
        with self.assertRaises(ValueError):
            module.validate_patch_series({})

    def test_kernel_opens_only_the_fixed_endpoints(self):
        module = self.vsock_checks
        kernel = module.load_kernel_source(ROOT)
        module.validate_endpoints(kernel)
        for invalid in (kernel + '\n\tstruct sockaddr_vm extra = { .svm_cid = 2, .svm_port = 6001 };', ''):
            with self.subTest(), self.assertRaises(ValueError):
                module.validate_endpoints(invalid)

    def test_guest_socket_buffers_keep_the_reviewed_limits(self):
        module = self.vsock_checks
        kernel = module.load_kernel_source(ROOT)
        module.validate_kernel_buffers(kernel)
        for source in ('',
                       kernel.replace('TERRA_TCP_SEGMENT_BYTES 65535', 'TERRA_TCP_SEGMENT_BYTES 65536'),
                       kernel.replace('TERRA_TCP_SEND_BYTES 49152', 'TERRA_TCP_SEND_BYTES 32768'),
                       kernel.replace('TERRA_UDP_QUEUE_BYTES 131072', 'TERRA_UDP_QUEUE_BYTES 65536'),
                       kernel.replace('TERRA_UDP_QUEUED_DATAGRAMS 48', 'TERRA_UDP_QUEUED_DATAGRAMS 96')):
            with self.subTest(source=source), self.assertRaises(ValueError):
                module.validate_kernel_buffers(source)

    def test_every_linux_build_checks_the_static_policy_without_kvm(self):
        release = (ROOT / '.github/workflows/release.yml').read_text()
        self.assertNotIn('native_vm_tests', release)
        self.assertIn('      release_sources: true', release)
        steps = WORKFLOW.split('      - name: Check seccomp policy\n')[1:]
        self.assertEqual(len(steps), 2)
        for step in steps:
            header, command = step.split('        run: ', 1)
            self.assertNotIn('continue-on-error', header)
            self.assertNotIn('kvm', header.lower())
            self.assertTrue(command.startswith('make policy-check\n'))

    def test_both_acceptance_runners_play_the_same_checks(self):
        """The Unix and Windows runners must not drift apart: same steps, same guest scripts, all present."""
        shell = (ROOT / 'acceptance/run.sh').read_text()
        powershell = (ROOT / 'acceptance/run.ps1').read_text()
        self.assertEqual(re.findall(r'^begin "(.+)"$', shell, re.M),
                         re.findall(r'^    Start-Step "(.+)"$', powershell, re.M))
        scripts = re.compile(r'(?:/suite/guest/|guest_check |Invoke-GuestCheck ")([a-z-]+\.sh)')
        used = set(scripts.findall(shell))
        self.assertEqual(used, set(scripts.findall(powershell)))
        for script in used:
            self.assertTrue((ROOT / 'acceptance/guest' / script).is_file(), script)
        for recipe in re.findall(r'^boxes="(.+)"$', shell, re.M)[0].split():
            self.assertTrue((ROOT / f'acceptance/recipes/{recipe}.yaml').is_file(), recipe)

    def test_every_platform_build_runs_the_acceptance_suite_and_releases_it(self):
        self.assertEqual(WORKFLOW.count('        run: sh acceptance/run.sh --terra dist/terra\n'), 3)
        self.assertEqual(WORKFLOW.count('        run: ./acceptance/run.ps1 -Terra dist/terra.exe\n'), 1)
        release = (ROOT / '.github/workflows/release.yml').read_text()
        self.assertIn('        run: cp -R acceptance stage/terra-acceptance\n', release)

    def test_releases_publish_both_acceptance_runners_as_checksummed_assets(self):
        """A runner fetched from the release, not from main, always understands that release's suite."""
        release = (ROOT / '.github/workflows/release.yml').read_text()
        for runner, published in (('run.sh', 'terra-acceptance.sh'), ('run.ps1', 'terra-acceptance.ps1')):
            self.assertIn(f'cp acceptance/{runner} stage/{published}\n', release)
            self.assertIn(f' {published}', re.search(r'assets=\(terra-\*\.tar\.gz[^)]*\)', release).group(0))
            self.assertIn(f'stage/{published}', re.search(r'assets=\(stage/terra-\*\.tar\.gz[^)]*\)', release).group(0))
            self.assertIn(f'            stage/{published}\n', release)

    @linux_workflow_shell_only
    def test_component_cleanup_preserves_runtime_wasm_fixtures(self):
        fixture_source = (ROOT / 'crates/terra-runtime/src/test_fixtures.rs').read_text()
        fixture_paths = re.findall(r'components/target/[^"\n]+\.wasm', fixture_source)
        self.assertTrue(fixture_paths)
        command = workflow_command('Reclaim component build space')
        with tempfile.TemporaryDirectory() as directory:
            subprocess.run(['bash', '-e', '-c', command], cwd=directory, check=True)
            for fixture in fixture_paths:
                artifact = Path(directory) / fixture
                artifact.parent.mkdir(parents=True, exist_ok=True)
                artifact.write_bytes(b'wasm-fixture')
            intermediate_targets = [Path(directory) / 'components/target' / target for target in (
                'release', 'debug', 'wasm32-unknown-unknown', 'wasm32-wasip3', 'x86_64-unknown-linux-gnu',
            )]
            for target in intermediate_targets:
                target.mkdir()
                (target / 'intermediate-artifact').write_bytes(b'intermediate')
            subprocess.run(['bash', '-e', '-c', command], cwd=directory, check=True)
            for fixture in fixture_paths:
                self.assertEqual((Path(directory) / fixture).read_bytes(), b'wasm-fixture')
            for target in intermediate_targets:
                self.assertFalse(target.exists(), target)

    @linux_workflow_shell_only
    def test_kvm_permissions_survive_device_initialization(self):
        """KVM's first open can trigger udev to discard a one-time user ACL."""
        self.assertEqual(WORKFLOW.count('      - name: Enable KVM access\n'), 2)
        for step in WORKFLOW.split('      - name: Enable KVM access\n')[1:]:
            self.assertIn("runner.environment == 'github-hosted'", step.split('        run:', 1)[0])
            command = workflow_command('Enable KVM access', '      - name: Enable KVM access\n' + step)
            for device in ('/dev/null', '/dev/terra-ci-missing-kvm'):
                with self.subTest(device=device), tempfile.TemporaryDirectory() as directory:
                    setup = command.replace('/dev/kvm', device)
                    gate = workflow_command('KVM gates').replace('/dev/kvm', device)
                    shell = f'''
kvm_acl=0
kvm_owner=''
kvm_mode=0660
kvm_rule=''
sudo() {{
case "$*" in
    'setfacl -m u:{os.getuid()}:rw {device}') kvm_acl=1 ;;
    'tee /etc/udev/rules.d/99-terra-kvm.rules') cat > kvm.rules ;;
    'udevadm control --reload-rules') kvm_rule=$(cat kvm.rules) ;;
    'chown {os.getuid()} {device}') kvm_owner={os.getuid()} ;;
    'chmod 0600 {device}') kvm_mode=0600 ;;
    *) echo "unexpected sudo: $*"; return 1 ;;
esac
}}
can_open_kvm() {{
test "$kvm_acl" = 1 || {{ test "$kvm_owner" = {os.getuid()} && test "$kvm_mode" = 0600; }}
}}
[() {{
if test "$1" = '!'; then
    shift
    ! [ "$@"
elif {{ test "$1" = -r || test "$1" = -w; }} && test "$2" = /dev/null; then
    can_open_kvm
else
    builtin [ "$@"
fi
}}
cargo() {{
can_open_kvm || return 1
echo native-test-command
echo 'test result: ok. 1 passed; 0 failed; 0 ignored;'
kvm_acl=0
kvm_owner=''
kvm_mode=0660
if test "$kvm_rule" = 'KERNEL=="kvm", OWNER="{os.getuid()}", MODE="0600", OPTIONS+="static_node=kvm"'; then
    kvm_owner={os.getuid()}
    kvm_mode=0600
fi
}}
{setup}
{gate}
'''
                    result = subprocess.run(
                        ['bash', '-e', '-o', 'pipefail', '-c', shell], text=True, cwd=directory,
                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=False,
                    )
                    self.assertEqual(result.returncode, int(device != '/dev/null'), result.stdout)
                    self.assertEqual(result.stdout.count('native-test-command'), 4 if device == '/dev/null' else 0)
                    if device != '/dev/null':
                        self.assertIn('require a native /dev/terra-ci-missing-kvm device', result.stdout)

    @linux_workflow_shell_only
    def test_native_gate_admission(self):
        with tempfile.TemporaryDirectory() as directory:
            missing_kvm = str(Path(directory) / 'missing-kvm')
            for step, runner_variable, is_mandatory in (
                ('KVM gates', 'LINUX_X64_VM_RUNNER', True),
                ('KVM product gates', 'LINUX_ARM64_VM_RUNNER', False),
            ):
                for has_kvm, has_access in ((False, False), (True, False), (True, True)):
                    for requested, runner in (
                        ('false', ''),
                        ('true', ''),
                        ('false', 'native-runner'),
                    ):
                        with self.subTest(step=step, has_kvm=has_kvm, has_access=has_access,
                                          requested=requested, runner=runner):
                            should_run = is_mandatory or requested == 'true' or bool(runner)
                            command = workflow_command(step).replace(
                                '/dev/kvm', '/dev/null' if has_kvm else missing_kvm,
                            )
                            command = command.replace('${{ inputs.native_vm_tests }}', requested)
                            command = command.replace('${{ vars.' + runner_variable + ' }}', runner)
                            if has_kvm and not has_access:
                                command = command.replace('[ ! -r /dev/null ]', 'true')
                            command = "cargo() { echo native-test-command; echo 'test result: ok. 1 passed; 0 failed; 0 ignored;'; }\n" + command
                            result = subprocess.run(
                                ['bash', '-e', '-o', 'pipefail', '-c', command],
                                text=True, cwd=directory, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                check=False,
                            )
                            self.assertEqual(
                                result.returncode, int(should_run and not has_access), result.stdout,
                            )
                            self.assertEqual(
                                'native-test-command' in result.stdout, should_run and has_access, result.stdout,
                            )
                            if not should_run:
                                self.assertIn('::notice', result.stdout)
                            elif not has_access:
                                self.assertIn('::error', result.stdout)
                                self.assertIn('cannot read/write' if has_kvm else 'require', result.stdout)


class BoundaryGateCheckTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location(
            'boundary_gates', ROOT / 'scripts/checks/check-boundary-gates.py')
        cls.gates = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.gates)

    def test_backends_are_every_arch_file_or_directory_of_a_hypervisor(self):
        with tempfile.TemporaryDirectory() as directory:
            backends = Path(directory)
            for path in ('kvm/x86_64.rs', 'kvm/kick.rs', 'whp/aarch64/mod.rs', 'memory/unix.rs', 'hvf.rs'):
                (backends / path).parent.mkdir(parents=True, exist_ok=True)
                (backends / path).write_text('')
            authority = {'component': {'p:i@1/x': ['f', '[resource-drop]r'], 'p:i@1/y': []}}
            self.assertEqual(self.gates.derived_keys(authority, backends), {
                'p:i@1/x#f', 'p:i@1/x#[resource-drop]r', 'exit-decode:kvm/x86_64', 'exit-decode:whp/aarch64',
            })

    def test_a_proved_record_over_a_clean_run_passes(self):
        log = ('Checking harness m::proofs::first...\n ** 2 of 2 cover properties satisfied\n'
               'VERIFICATION:- SUCCESSFUL\nChecking harness n::second...\n ** 1 of 1 cover properties satisfied\n'
               'VERIFICATION:- SUCCESSFUL\n')
        record = {
            'p:i@1/x#f': {'proofs': ['first', 'n::second']},
            'exit-decode:kvm/x86_64': {'trusted': 'a reason'},
            'exit:Halt': {'unproved': 'a note'},
        }
        tally, errors = self.gates.check(record, {'p:i@1/x#f', 'exit-decode:kvm/x86_64'}, log)
        self.assertEqual((tally, errors), ('gates: 1 proved, 1 trusted, 1 unproved of 3', []))

    def test_every_gap_in_the_run_or_the_record_is_refused(self):
        clean = 'Checking harness m::first...\n ** 1 of 1 cover properties satisfied\nVERIFICATION:- SUCCESSFUL\n'
        derived = {'p:i@1/x#f'}
        proved = {'p:i@1/x#f': {'proofs': ['first']}}
        cases = [
            (proved, clean + 'kani failed\n', 'a Kani run failed before it verified'),
            (proved, clean + 'Checking harness m::broken...\nVERIFICATION:- FAILED\n', 'm::broken: did not verify'),
            (proved, clean.replace('1 of 1', '0 of 1'), 'm::first: left a kani::cover! unsatisfied'),
            (proved, clean.replace('1 of 1 cover properties satisfied', '0 of 1 cover properties satisfied (1 unreachable)'),
             'm::first: left a kani::cover! unsatisfied'),
            (proved, clean.replace(' ** 1 of 1 cover properties satisfied\n', ''), 'm::first: printed no cover summary'),
            (proved,
             'Checking harness m::first...\n ** 0 of 1 cover properties satisfied\n ** 1 of 1 cover properties satisfied\nVERIFICATION:- SUCCESSFUL\n',
             'm::first: left a kani::cover! unsatisfied'),
            (proved, clean + 'Checking harness m::crashed...\n', 'm::crashed: no verification result'),
            (proved, 'Checking harness m::cut...\n' + clean, 'm::cut: no verification result'),
            (proved, clean + clean, 'm::first: checked more than once'),
            ({}, clean, 'p:i@1/x#f: no entry'),
            ({**proved, 'exits:Halt': {'trusted': 'a reason'}}, clean, 'exits:Halt: no source derives this key'),
            ({'p:i@1/x#f': {'proofs': []}}, clean,
             'p:i@1/x#f: needs exactly one of a proofs list, a trusted reason or an unproved note'),
            ({'p:i@1/x#f': {'proofs': 'first'}}, clean,
             'p:i@1/x#f: needs exactly one of a proofs list, a trusted reason or an unproved note'),
            ({'p:i@1/x#f': {'proofs': ['first'], 'trusted': 'both'}}, clean,
             'p:i@1/x#f: needs exactly one of a proofs list, a trusted reason or an unproved note'),
            ({'p:i@1/x#f': {'trusted': '   '}}, clean,
             'p:i@1/x#f: needs exactly one of a proofs list, a trusted reason or an unproved note'),
            ({'p:i@1/x#f': {'unproved': '\t\n'}}, clean,
             'p:i@1/x#f: needs exactly one of a proofs list, a trusted reason or an unproved note'),
            ({'p:i@1/x#f': {'proofs': ['   ']}}, clean,
             'p:i@1/x#f: needs exactly one of a proofs list, a trusted reason or an unproved note'),
            ({'p:i@1/x#f': {'proofs': ['first', 'first']}}, clean,
             'p:i@1/x#f: needs exactly one of a proofs list, a trusted reason or an unproved note'),
            ({'p:i@1/x#f': {'proofs': ['renamed']}}, clean, 'p:i@1/x#f: renamed matches 0 harnesses in the log'),
            (proved, clean + clean.replace('m::first', 'n::first'), 'p:i@1/x#f: first matches 2 harnesses in the log'),
        ]
        for record, log, error in cases:
            with self.subTest(error=error):
                self.assertIn(error, self.gates.check(record, derived, log)[1])

    def test_unproved_gates_fail_once_they_are_no_longer_allowed(self):
        record = {'p:i@1/x#f': {'unproved': 'a note'}}
        self.gates.ALLOWS_UNPROVED = False
        try:
            self.assertEqual(self.gates.check(record, {'p:i@1/x#f'}, '')[1], ['p:i@1/x#f: unproved'])
        finally:
            self.gates.ALLOWS_UNPROVED = True

    def test_duplicate_record_keys_are_refused(self):
        import json
        text = '{"p:i@1/x#f": {"trusted": "a"}, "p:i@1/x#f": {"trusted": "b"}}'
        with self.assertRaisesRegex(ValueError, 'duplicate JSON key: p:i@1/x#f'):
            json.loads(text, object_pairs_hook=self.gates.reject_duplicate_keys)

    def test_boundary_gate_record_covers_derived_gates(self):
        import json
        record = json.loads(
            self.gates.RECORD.read_text(),
            object_pairs_hook=self.gates.reject_duplicate_keys,
        )
        derived = self.gates.derived_keys(
            json.loads(self.gates.AUTHORITY.read_text()),
            self.gates.BACKENDS,
        )
        self.assertEqual(self.gates.record_errors(record, derived), [])
        self.assertEqual(self.gates.cited_test_errors(record, self.gates.rust_functions()), [])

    def test_a_trusted_reason_cites_only_tests_that_exist(self):
        record = {
            'p:i@1/x#f': {'trusted': 'pinned by (a_test_that_exists, a_test_since_renamed)'},
            'p:i@1/x#g': {'unproved': 'needs a_proof_nobody_wrote_yet'},
        }
        self.assertEqual(
            self.gates.cited_test_errors(record, {'a_test_that_exists'}),
            ['p:i@1/x#f: cites a_test_since_renamed, which no Rust function defines'],
        )

if __name__ == '__main__':
    unittest.main()
