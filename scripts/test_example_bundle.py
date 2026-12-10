"""The shipped inventory and tests must operate on the acquired bytes."""
import hashlib
import contextlib
import io
import sys
import tarfile
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock


def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(filename))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


bundle = load('example_bundle', 'example_bundle.py')
verifier = load('verify_examples', 'verify-example-bundle.py')
artifacts = load('release_artifacts', 'release_artifacts.py')
producer = load('example_producer', 'example-bundle.py')


class ExampleBundleTests(unittest.TestCase):
    def test_retired_and_private_advertised_content_is_rejected(self):
        retired = ''.join(('euh', 'foria'))
        for text in (retired.upper(), retired.title(), '[source](https://github.com/raysofspace/enumeray)',
                     '<a href="https://github.com/raysofspace/enumeray/blob/main/README.md">source</a>',
                     'https://github.com/raysofspace/enumeray.git',
                     'https://www.github.com/raysofspace/enumeray',
                     'https://github.com/raysofspace/enumeray/releases/tag/v1'):
            with self.subTest(text=text), tempfile.TemporaryDirectory() as temporary:
                (Path(temporary) / 'README.md').write_text(text)
                with self.assertRaisesRegex(ValueError, 'Retired or private'):
                    verifier.verify_public_content(Path(temporary))
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'README.md').write_text('[source](https://github.com/raysofspace/enumeray-cli)')
            (root / 'compatibility.json').write_text('{"repository":"https://github.com/raysofspace/enumeray"}')
            verifier.verify_public_content(root)

    def test_retired_names_are_rejected_in_decoded_programs_and_machine_provenance(self):
        retired = ''.join(('euh', 'foria'))
        for filename in ('verify-examples.py', 'examples/scientific/program.py',
                         'examples/opaque.data', 'compatibility.json'):
            with self.subTest(filename=filename), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                target = root / filename
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text('# ' + retired.upper() + '\n')
                with self.assertRaisesRegex(ValueError, 'Retired or private'):
                    verifier.verify_public_content(root)
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            shutil.copyfile(Path(__file__).with_name('verify-example-bundle.py'), root / 'verify-examples.py')
            (root / 'binary.bin').write_bytes(bytes((255, 254, 0)))
            verifier.verify_public_content(root)

    def test_assembly_checks_the_copied_verifier_before_returning(self):
        retired = ''.join(('euh', 'foria'))
        original = bundle.shutil.copy2

        def altered_copy(source, target, *args, **kwargs):
            result = original(source, target, *args, **kwargs)
            if Path(target).name == 'verify-examples.py':
                with Path(target).open('a') as output:
                    output.write('# ' + retired + '\n')
            return result

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / 'source'
            root.mkdir()
            with mock.patch.object(bundle.shutil, 'copy2', side_effect=altered_copy):
                with self.assertRaisesRegex(ValueError, 'Retired or private'):
                    self.assemble(root, Path(temporary) / 'bundle')

    def assemble(self, root, destination):
        for relative in bundle.GUIDES:
            guide = root / relative
            guide.parent.mkdir(parents=True, exist_ok=True)
            guide.write_text('A standalone guide.\n')
        examples = root / 'crates/cli/examples'
        examples.mkdir()
        (examples / 'README.md').write_text('[guide](../AUTHOR_GUIDE.md)\n')
        for name in ('scalar_model', 'collections'):
            project = root / 'examples' / name
            project.mkdir(parents=True)
            (project / 'value.py').write_text('ANSWER = 42\n')
            (project / 'test_fixture.py').write_text(
                'import unittest\nimport value\nclass Fixture(unittest.TestCase):\n'
                ' def test_local_import(self):\n  self.assertEqual(value.ANSWER, 42)\n')
        shutil.copytree(Path(__file__).resolve().parents[1] / 'examples/http-contract',
                        root / 'examples/http-contract', ignore=shutil.ignore_patterns('__pycache__', '*.pyc'))
        for name in ('meter-check', 'slurm-share'):
            shutil.copytree(Path(__file__).resolve().parents[1] / 'examples' / name,
                            root / 'examples' / name, ignore=shutil.ignore_patterns('__pycache__', '*.pyc'))
        shutil.copytree(Path(__file__).resolve().parents[1] / 'examples/scientific',
                        root / 'examples/scientific', ignore=shutil.ignore_patterns('__pycache__', '*.pyc'))
        (root / 'examples/http-contract/README.md').write_text(
            '[workflow](HTTP_WORKFLOWS.md)\n[inputs](digest-vectors/)\n[automation](../../crates/cli/CLI_AUTOMATION.md)\n')
        (root / 'LICENSE').write_text('License\n')
        (root / 'scripts').mkdir()
        shutil.copyfile(Path(__file__).with_name('verify-example-bundle.py'), root / 'scripts/verify-example-bundle.py')
        templates = root / 'crates/cli/starter-kit'
        templates.mkdir()
        for name in ('protocol.py', 'wrapper.py', 'model.py', 'test_protocol.py', 'test_starter.py',
                     'model.sbatch', 'python.py', 'executable.py', 'demo_solver.py', 'README.md'):
            (templates / name).write_text('# embedded asset ' + name + '\n')
        destination.mkdir()

        def generate(command, **kwargs):
            project = Path(command[command.index('--directory') + 1])
            shutil.copytree(root / 'examples/scalar_model', project)
            kind = command[command.index('--kind') + 1]
            io = command[command.index('--io') + 1]
            for name, contents in bundle.starter_assets(root, kind, io).items():
                (project / name).write_bytes(contents)

        with mock.patch.object(bundle.subprocess, 'run', side_effect=generate):
            return bundle.assemble_examples(root, destination, root / 'enumeray',
                                            {'revision': 'a' * 40, 'clean': False}, '0.1.0')

    def test_standalone_producer_retains_actual_content_identity_without_changing_base_identity(self):
        with tempfile.TemporaryDirectory() as temporary:
            parent = Path(temporary); root = parent / 'source'; root.mkdir()
            (root / 'Cargo.lock').write_text('version = 4\n')
            (root / 'source.rs').write_text('selected source bytes\n')
            subprocess.run(['git', 'init', '-q', str(root)], check=True)
            subprocess.run(['git', '-C', str(root), 'add', '.'], check=True)
            subprocess.run(['git', '-C', str(root), '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.org', 'commit', '-qm', 'Source'], check=True)
            selected = producer.artifacts.source_identity(root)
            content = producer.artifacts.content_identity(root)['content_sha256']
            original_run = subprocess.check_output
            def run(command, **kwargs):
                if command[0] == 'cargo':
                    return json.dumps({'packages': [{'name': 'enumeray-cli', 'version': '0.1.0'}]})
                if Path(command[0]).name == 'enumeray':
                    return 'enumeray 0.1.0\n'
                return original_run(command, **kwargs)
            def assemble(root, destination, binary, source, version, release):
                result = {'format_version': 1, 'version': version, 'source': source, 'files': {}}
                (destination / 'examples-manifest.json').write_text(json.dumps(result))
                return result
            output = io.StringIO()
            with mock.patch.object(producer.subprocess, 'check_output', side_effect=run), mock.patch.object(producer.bundle, 'assemble_examples', side_effect=assemble), mock.patch.object(sys, 'argv', ['example-bundle.py', '--source', str(root), '--binary', str(root / 'enumeray'), '--output', str(parent / 'out'), '--revision', selected['revision'], '--release']), contextlib.redirect_stdout(output):
                producer.main()
            result = json.loads(output.getvalue())
            self.assertEqual(result['manifest']['source'], {**selected, 'content_sha256': content})
            with tarfile.open(result['archive']) as archive:
                embedded = json.load(archive.extractfile(result['root'] + '/examples-manifest.json'))
            self.assertEqual(embedded['source']['content_sha256'], content)
            self.assertEqual(producer.artifacts.source_identity(root), selected)
            self.assertNotIn('content_sha256', selected)

    def test_documented_download_runs_without_the_source_tree(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / 'source'
            root.mkdir()
            destination = Path(temporary) / 'enumeray-examples-0.1.0-test'
            manifest = self.assemble(root, destination)
            download = Path(temporary) / 'download'
            artifacts.archive_directory(destination, download / 'model-examples.tar.gz')
            shutil.rmtree(root)
            shutil.rmtree(destination)

            guide = Path(__file__).resolve().parents[1] / 'crates/cli/AUTHOR_GUIDE.md'
            offline = guide.read_text().split('## Run the downloaded model examples offline\n', 1)[1]
            commands = offline.split('```sh\n', 1)[1].split('\n```', 1)[0]
            output = subprocess.check_output(['sh', '-e', '-c', commands], cwd=download, text=True)
            self.assertEqual(json.loads(output)['file_count'], len(manifest['files']))

            destination = download / destination.name
            self.assertFalse(any(destination.rglob('__pycache__')))
            self.assertIn('[guide](../AUTHOR_GUIDE.md)', (destination / 'examples/README.md').read_text())
            self.assertIn('examples/http-contract', manifest['projects'])
            for name in ('raw-http.py', 'collection-identity.py', 'digest-vectors/vectors.json', 'files/nested/café.txt'):
                self.assertIn('examples/http-contract/' + name, manifest['files'])
            readme = (destination / 'examples/http-contract/README.md').read_text()
            self.assertIn('[workflow](HTTP_WORKFLOWS.md)', readme)
            self.assertIn('[inputs](digest-vectors)', readme)
            self.assertIn('[automation](../../CLI_AUTOMATION.md)', readme)

    def test_http_vectors_run_offline_and_reject_a_stale_digest_input(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / 'source'
            root.mkdir()
            destination = Path(temporary) / 'bundle'
            manifest = self.assemble(root, destination)
            # Keep the inventory internally consistent so qualification must
            # catch the scientific-identity mismatch by executing the vectors.
            relative = 'examples/http-contract/digest-vectors/mixed-requested.bytes.json'
            (destination / relative).write_bytes(b'[]')
            manifest['files'][relative] = hashlib.sha256(b'[]').hexdigest()
            (destination / 'examples-manifest.json').write_text(json.dumps(manifest))
            shutil.rmtree(root)
            with self.assertRaises(subprocess.CalledProcessError):
                verifier.verify_examples(destination)

    def test_same_version_stale_embedded_protocol_is_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / 'source'
            root.mkdir()
            destination = Path(temporary) / 'bundle'
            self.assemble(root, destination)
            project = destination / 'starter-kit/python-json'
            (project / 'protocol.py').write_text('# old same-version protocol\n')
            with self.assertRaisesRegex(ValueError, 'stale starter assets: protocol.py'):
                bundle.audit_starter(root, project, 'python', 'json')

    def test_manifest_rejects_modified_extra_and_linked_code_before_tests(self):
        for failure in ('changed', 'extra', 'link'):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary) / 'source'
                root.mkdir()
                destination = Path(temporary) / 'bundle'
                self.assemble(root, destination)
                code = destination / 'examples/scalar_model/value.py'
                if failure == 'changed':
                    code.write_text('ANSWER = 0\n')
                elif failure == 'extra':
                    (code.parent / 'unlisted.py').write_text('')
                else:
                    code.unlink()
                    code.symlink_to(root / 'examples/scalar_model/value.py')
                with mock.patch.object(verifier.subprocess, 'run') as run:
                    with self.assertRaises(ValueError):
                        verifier.verify_examples(destination)
                    run.assert_not_called()

    def test_manifest_rejects_traversal(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / 'source'
            root.mkdir()
            destination = Path(temporary) / 'bundle'
            manifest = self.assemble(root, destination)
            manifest['files']['../outside'] = 'a' * 64
            (destination / 'examples-manifest.json').write_text(json.dumps(manifest))
            with self.assertRaisesRegex(ValueError, 'inventory'):
                verifier.verify_manifest(destination)

    def test_examples_archive_is_deterministic_and_carries_exact_manifest_bytes(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / 'source'
            root.mkdir()
            destination = Path(temporary) / 'bundle'
            self.assemble(root, destination)
            archive = Path(temporary) / 'bundle.tar.gz'
            artifacts.archive_directory(destination, archive)
            original = archive.read_bytes()
            artifacts.archive_directory(destination, archive)
            self.assertEqual(original, archive.read_bytes())
            self.assertIn(hashlib.sha256(original).hexdigest(), Path(str(archive) + '.sha256').read_text())
            import tarfile
            with tarfile.open(archive) as tar:
                self.assertEqual(tar.extractfile('bundle/examples-manifest.json').read(),
                                 (destination / 'examples-manifest.json').read_bytes())

    def test_development_inventory_excludes_git_ignored_local_files(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            subprocess.run(['git', 'init', '-q', str(root)], check=True)
            (root / '.gitignore').write_text('*.secret\n__pycache__/\n')
            source = root / 'examples'
            source.mkdir()
            (source / 'wrapper.py').write_text('# current untracked source\n')
            (source / 'credential.secret').write_text('local private bytes\n')
            (source / '__pycache__').mkdir()
            (source / '__pycache__/wrapper.pyc').write_bytes(b'cache')
            bundle.copy_project(source, root / 'export', root=root)
            self.assertEqual([path.name for path in (root / 'export').iterdir()], ['wrapper.py'])

    def test_source_links_are_rejected_and_python_caches_are_excluded(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / 'source'
            source.mkdir()
            (source / 'module.py').write_text('')
            (source / '__pycache__').mkdir()
            (source / '__pycache__/module.pyc').write_bytes(b'cache')
            bundle.copy_project(source, root / 'copy')
            self.assertFalse((root / 'copy/__pycache__').exists())
            (source / 'link').symlink_to(source / 'module.py')
            with self.assertRaisesRegex(ValueError, 'regular files'):
                bundle.copy_project(source, root / 'linked-copy')


if __name__ == '__main__':
    unittest.main()
