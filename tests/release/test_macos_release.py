"""Offline macOS distribution fixtures. No Apple tools or real credentials are used."""

import base64
import importlib.util
import io
import json
import os
import pathlib
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from types import SimpleNamespace
from unittest.mock import patch

ROOT = pathlib.Path(__file__).resolve().parents[2]
TEAM = 'TEAM123456'
IDENTITY = '1234567890abcdef' * 2 + '12345678'
VERSION = '0.1.0-fixture.1'
SUBMISSION = '12345678-1234-1234-1234-123456789abc'
SIGNATURE = (f'Authority=Developer ID Application: Fixture ({TEAM})\nTeamIdentifier={TEAM}\n'
	'Timestamp=Dec 2, 2026 at 12:00:00\nCodeDirectory v=20500 size=123 flags=0x10000(runtime)\n')


def load(name, path):
	spec = importlib.util.spec_from_file_location(name, path)
	module = importlib.util.module_from_spec(spec)
	spec.loader.exec_module(module)
	return module


macos = load('macos_release', ROOT / 'scripts/macos_release.py')
release = load('macos_release_notes', ROOT / 'scripts/release.py')


def app_fixture(app):
	(app / 'Contents/MacOS').mkdir(parents=True)
	(app / 'Contents/Resources').mkdir()
	info = {'CFBundleIdentifier': macos.IDENTIFIER, 'CFBundleShortVersionString': VERSION,
		'CFBundleExecutable': 'testd-gui'}
	(app / 'Contents/Info.plist').write_bytes(plistlib.dumps(info))
	(app / 'Contents/MacOS/testd-gui').write_bytes(b'\xcf\xfa\xed\xfe' + b'fixture executable')
	shutil.copyfile(ROOT / 'packaging/macos/PrivacyInfo.xcprivacy',
		app / 'Contents/Resources/PrivacyInfo.xcprivacy')
	return app


def fixture_secrets():
	return dict(zip(macos.SECRET_NAMES, (
		base64.b64encode(b'fixture certificate').decode(), 'fixture import password',
		base64.b64encode(b'fixture API key').decode(), 'KEY1234567', SUBMISSION,
	)))


class NativeFixture:
	def __init__(self):
		self.calls = []
		self.payload = None

	def __call__(self, command, timeout=120):
		command = [str(value) for value in command]
		self.calls.append(command)
		output = ''
		if command[0] == 'ditto':
			if '-c' in command:
				pathlib.Path(command[-1]).write_bytes(b'fixture archive')
			else:
				shutil.copytree(command[1], command[2], symlinks=True)
		elif command[:2] == ['hdiutil', 'create']:
			self.payload = pathlib.Path(command[command.index('-srcfolder') + 1])
			pathlib.Path(command[-1]).write_bytes(b'fixture disk image')
		elif command[:2] == ['hdiutil', 'attach']:
			mount = pathlib.Path(command[command.index('-mountpoint') + 1])
			shutil.copytree(self.payload, mount, symlinks=True, dirs_exist_ok=True)
		elif command[:2] == ['codesign', '--display']:
			output = SIGNATURE
		elif command[:3] == ['xcrun', 'notarytool', 'submit']:
			output = json.dumps({'id': SUBMISSION, 'status': 'Accepted'})
		elif command[0] == 'spctl':
			output = 'accepted\nsource=Notarized Developer ID\n'
		return subprocess.CompletedProcess(command, 0, stdout=output, stderr='')


class MacosDistributionTests(unittest.TestCase):
	def setUp(self):
		self.temporary = tempfile.TemporaryDirectory()
		self.addCleanup(self.temporary.cleanup)
		self.root = pathlib.Path(self.temporary.name)
		self.app = app_fixture(self.root / 'source/Testd.app')
		self.args = SimpleNamespace(app=self.app, dmg=self.root / 'bundle/Testd.dmg',
			record=self.root / 'dist/signing.json', work_dir=self.root / 'signing',
			identity=IDENTITY, team_id=TEAM, version=VERSION, ci_credentials=False,
			keychain=self.root / 'provisioned.keychain-db', notary_profile='fixture-profile')

	@unittest.skipIf(os.name == 'nt', 'not applicable: the macOS image fixture uses POSIX symlinks')
	def test_signs_and_staples_app_before_building_and_notarizing_dmg(self):
		original = {path.relative_to(self.app): path.read_bytes() for path in self.app.rglob('*') if path.is_file()}
		native = NativeFixture()
		with patch.object(macos, 'run', side_effect=native):
			macos.sign(self.args)
		calls = native.calls
		app_staple = next(index for index, call in enumerate(calls)
			if call[:3] == ['xcrun', 'stapler', 'staple'] and call[-1].endswith('.app'))
		create = next(index for index, call in enumerate(calls) if call[:2] == ['hdiutil', 'create'])
		dmg_sign = next(index for index, call in enumerate(calls)
			if call[0] == 'codesign' and '--sign' in call and call[-1].endswith('.dmg'))
		submissions = [index for index, call in enumerate(calls) if call[:3] == ['xcrun', 'notarytool', 'submit']]
		self.assertEqual(len(submissions), 2)
		self.assertLess(submissions[0], app_staple)
		self.assertLess(app_staple, create)
		self.assertLess(create, dmg_sign)
		self.assertLess(dmg_sign, submissions[1])
		self.assertTrue(any(call[:2] == ['hdiutil', 'attach'] and '-readonly' in call for call in calls))
		self.assertEqual(calls[-1][:2], ['hdiutil', 'detach'])
		for call in calls:
			if call[0] == 'codesign' and '--sign' in call:
				self.assertNotIn('--deep', call)
				self.assertIn('--timestamp', call)
				self.assertFalse(pathlib.Path(call[-1]).is_relative_to(self.app))
		self.assertEqual(original,
			{path.relative_to(self.app): path.read_bytes() for path in self.app.rglob('*') if path.is_file()})
		record = json.loads(self.args.record.read_text())
		self.assertEqual(record['dmg_sha256'], macos.file_digest(self.args.dmg))
		self.assertEqual(record['app_notarization'], {'id': SUBMISSION, 'status': 'Accepted'})
		self.assertEqual(record['dmg_notarization'], {'id': SUBMISSION, 'status': 'Accepted'})
		self.assertNotIn('fixture-profile', self.args.record.read_text())
		self.assertEqual(os.readlink(self.args.work_dir / 'payload/Applications'), '/Applications')
		final = self.root / 'dist/Testd.dmg'
		shutil.copy2(self.args.dmg, final)
		with patch.object(macos, 'verify_dmg') as verify:
			macos.verify(SimpleNamespace(dmg=final, record=self.args.record, version=VERSION, team_id=TEAM))
		verify.assert_called_once_with(final, VERSION, TEAM)
		final.write_bytes(b'changed after packaging')
		with patch.object(macos, 'verify_dmg') as verify, self.assertRaisesRegex(ValueError, 'signing record'):
			macos.verify(SimpleNamespace(dmg=final, record=self.args.record, version=VERSION, team_id=TEAM))
		verify.assert_not_called()

	def test_nested_macho_is_selected_before_its_framework(self):
		framework = self.app / 'Contents/Frameworks/Fixture.framework'
		binary = framework / 'Versions/A/Fixture'
		binary.parent.mkdir(parents=True)
		binary.write_bytes(b'\xca\xfe\xba\xbe' + b'fixture fat binary')
		paths = macos.nested_code(self.app)
		self.assertLess(paths.index(binary), paths.index(framework))
		self.assertIn(self.app / 'Contents/MacOS/testd-gui', paths)
		self.assertNotIn(self.app / 'Contents/Resources/PrivacyInfo.xcprivacy', paths)

	def test_existing_outputs_are_retained_before_credentials_are_accessed(self):
		for field in ('dmg', 'record', 'work_dir'):
			with self.subTest(field=field):
				path = getattr(self.args, field)
				path.parent.mkdir(parents=True, exist_ok=True)
				path.write_bytes(b'retained artifact')
				with patch.object(macos, 'credentials') as credentials, self.assertRaises(FileExistsError):
					macos.sign(self.args)
				credentials.assert_not_called()
				self.assertEqual(path.read_bytes(), b'retained artifact')
				path.unlink()

	def test_wrong_identity_version_or_privacy_fails_before_credentials(self):
		with patch.object(macos, 'credentials') as credentials:
			for identity in ('-', 'Developer ID Application: Fixture', None):
				self.args.identity = identity
				with self.subTest(identity=identity), self.assertRaisesRegex(ValueError, 'fingerprint'):
					macos.sign(self.args)
			self.args.identity = IDENTITY
			self.args.version = '9.9.9'
			with self.assertRaisesRegex(ValueError, 'version'):
				macos.sign(self.args)
			self.args.version = VERSION
			(self.app / 'Contents/Resources/PrivacyInfo.xcprivacy').write_text('changed')
			with self.assertRaisesRegex(ValueError, 'privacy'):
				macos.sign(self.args)
		credentials.assert_not_called()

	def test_notarization_requires_accepted_json_and_a_submission_id(self):
		for value in ('not JSON', '[]', '{}', '{"status":"In Progress"}',
				json.dumps({'status': 'Accepted', 'id': 'invalid'})):
			result = subprocess.CompletedProcess([], 0, stdout=value, stderr='warning outside JSON')
			with self.subTest(value=value), patch.object(macos, 'run', return_value=result), \
					self.assertRaisesRegex(ValueError, 'not Accepted'):
				macos.notarize(self.args.dmg, ['--keychain-profile', 'fixture'])

	def test_notarization_rejection_keeps_public_id_without_echoing_other_output(self):
		result = subprocess.CompletedProcess([], 0,
			stdout=json.dumps({'id': SUBMISSION, 'status': 'Invalid', 'message': 'withheld detail'}), stderr='')
		with patch.object(macos, 'run', return_value=result), self.assertRaises(ValueError) as error:
			macos.notarize(self.args.dmg, ['--keychain-profile', 'fixture'])
		self.assertIn(SUBMISSION, str(error.exception))
		self.assertIn('Invalid', str(error.exception))
		self.assertNotIn('withheld detail', str(error.exception))

	def test_rejected_app_notarization_stops_before_image_creation(self):
		native = NativeFixture()
		with patch.object(macos, 'run', side_effect=native), \
				patch.object(macos, 'notarize', side_effect=ValueError('not Accepted')), \
				self.assertRaisesRegex(ValueError, 'not Accepted'):
			macos.sign(self.args)
		self.assertFalse(any(call[:2] == ['hdiutil', 'create'] for call in native.calls))
		self.assertFalse(self.args.record.exists())
		self.assertTrue(self.args.work_dir.exists())

	def test_signatures_require_expected_team_developer_id_timestamp_and_runtime(self):
		for old, new, message in ((TEAM, 'WRONG12345', 'Team ID'),
				('Authority=Developer ID Application:', 'Authority=Apple Development:', 'Developer ID'),
				('Timestamp=', 'Signed Time=', 'timestamp'), ('(runtime)', '(none)', 'runtime'),
				('Timestamp=Dec 2, 2026 at 12:00:00', 'Timestamp=none', 'timestamp')):
			result = subprocess.CompletedProcess([], 0, stdout='', stderr=SIGNATURE.replace(old, new))
			with self.subTest(message=message), patch.object(macos, 'run', return_value=result), \
					self.assertRaisesRegex(ValueError, message):
				macos.verify_hardened_code(self.app, TEAM)

	def test_final_mounted_app_is_checked_and_image_detached_on_failure(self):
		self.args.dmg.parent.mkdir()
		self.args.dmg.write_bytes(b'fixture disk image')
		native = NativeFixture()
		native.payload = self.app.parent
		with patch.object(macos, 'run', side_effect=native), \
				patch.object(macos, 'verify_app', side_effect=ValueError('mounted app rejected')) as verify, \
				self.assertRaisesRegex(ValueError, 'mounted app rejected'):
			macos.verify_dmg(self.args.dmg, VERSION, TEAM)
		self.assertNotEqual(verify.call_args.args[0], self.app)
		self.assertEqual(native.calls[-1][:2], ['hdiutil', 'detach'])

	def test_gatekeeper_success_requires_notarized_developer_id(self):
		result = subprocess.CompletedProcess([], 0, stdout='accepted\nsource=Developer ID\n', stderr='')
		with patch.object(macos, 'run', return_value=result), self.assertRaisesRegex(ValueError, 'Gatekeeper'):
			macos.assess(self.app, 'execute')


class MacosCredentialTests(unittest.TestCase):
	def test_missing_secret_names_fail_before_native_commands(self):
		with patch.dict(os.environ, {}, clear=True), patch.object(macos, 'run') as run, \
				self.assertRaisesRegex(ValueError, 'missing secret references') as error:
			with macos.ci_credentials():
				self.fail('credentials must not be yielded')
		run.assert_not_called()
		self.assertIn('TESTD_MACOS_CERTIFICATE_P12_BASE64', str(error.exception))

	def test_malformed_secret_material_fails_without_echoing_it(self):
		values = fixture_secrets()
		values['TESTD_MACOS_CERTIFICATE_P12_BASE64'] = 'invalid fixture base64!'
		with patch.dict(os.environ, values, clear=True), patch.object(macos, 'run') as run, \
				self.assertRaisesRegex(ValueError, 'valid base64') as error:
			with macos.ci_credentials():
				self.fail('credentials must not be yielded')
		run.assert_not_called()
		self.assertNotIn(values['TESTD_MACOS_CERTIFICATE_P12_BASE64'], str(error.exception))

	def test_ci_keychain_is_isolated_private_and_removed_on_failure(self):
		calls = []
		def native(command, timeout=120):
			calls.append([str(value) for value in command])
		with patch.dict(os.environ, fixture_secrets(), clear=True), patch.object(macos, 'run', side_effect=native):
			with self.assertRaisesRegex(RuntimeError, 'fixture stop'):
				with macos.ci_credentials() as (keychain, notary):
					certificate = keychain.parent / 'developer-id.p12'
					key = pathlib.Path(notary[1])
					self.assertEqual(certificate.read_bytes(), b'fixture certificate')
					if os.name != 'nt':
						self.assertEqual(certificate.stat().st_mode & 0o777, 0o600)
						self.assertEqual(key.stat().st_mode & 0o777, 0o600)
					raise RuntimeError('fixture stop')
		self.assertFalse(keychain.parent.exists())
		self.assertEqual(calls[-1][:2], ['security', 'delete-keychain'])
		self.assertFalse(any(call[1] in ('list-keychains', 'default-keychain') for call in calls))

	def test_native_failures_do_not_expose_argv_output_or_inherited_secrets(self):
		secret = 'fixture private value'
		results = (subprocess.CompletedProcess([], 1, stdout=secret, stderr=secret),
			subprocess.TimeoutExpired(['security', secret], 120, output=secret))
		for result in results:
			options = {'side_effect': result} if isinstance(result, Exception) else {'return_value': result}
			with self.subTest(result=type(result).__name__), patch.dict(os.environ, fixture_secrets()), \
					patch.object(macos.subprocess, 'run', **options) as run, \
					self.assertRaises(RuntimeError) as error:
				macos.run(['security', 'import', '-P', secret])
			self.assertNotIn(secret, str(error.exception))
			self.assertTrue(run.call_args.kwargs['capture_output'])
			self.assertEqual(run.call_args.kwargs['timeout'], 120)
			self.assertFalse(set(macos.SECRET_NAMES) & run.call_args.kwargs['env'].keys())

	def test_non_macos_cli_refuses_before_any_native_command(self):
		with patch.object(macos.platform, 'system', return_value='Linux'), \
				patch.object(macos, 'run') as run, self.assertRaisesRegex(ValueError, 'native Mac'):
			macos.require_macos()
		run.assert_not_called()


class MacosWorkflowTests(unittest.TestCase):
	def test_signed_mode_verifies_distributed_image_before_upload_with_scoped_secrets(self):
		workflow = (ROOT / '.github/workflows/release.yml').read_text()
		bundle = workflow.split('\n  bundle:\n', 1)[1].split('\n  sbom:\n', 1)[0]
		sign = bundle.split('      - name: Sign, notarize, staple and verify macOS app and DMG\n', 1)[1]
		sign = sign.split('\n      - ', 1)[0]
		verify = bundle.split('      - name: Verify the final distributed macOS DMG and its mounted app\n', 1)[1]
		verify = verify.split('\n      - ', 1)[0]
		condition = "if: runner.os == 'macOS' && steps.macos.outputs.mode == 'developer-id'"
		self.assertIn(condition, sign)
		self.assertIn(condition, verify)
		for name in macos.SECRET_NAMES:
			self.assertEqual(workflow.count('${{ secrets.' + name + ' }}'), 1)
			self.assertIn('${{ secrets.' + name + ' }}', sign)
			self.assertNotIn(name, verify)
		self.assertIn('--formats ${{ steps.macos.outputs.formats || matrix.formats }}', bundle)
		self.assertIn('--dmg dist/Testd_', verify)
		self.assertIn('--record dist/${{ matrix.target }}.macos-signing.json', verify)
		self.assertLess(bundle.index('scripts/macos_release.py sign'), bundle.index('scripts/release.py package'))
		self.assertLess(bundle.index('scripts/release.py package'), bundle.index('scripts/macos_release.py verify'))
		self.assertLess(bundle.index('scripts/macos_release.py verify'), bundle.index('actions/upload-artifact'))
		self.assertIn('default: unsigned', workflow)
		self.assertIn("vars.TESTD_MACOS_DISTRIBUTION || 'unsigned'", workflow)

	@unittest.skipIf(os.name == 'nt', 'not applicable: macOS distribution selection runs on a POSIX host')
	@unittest.skipUnless(shutil.which('bash'), 'not applicable: workflow selection uses the runner Bash shell')
	def test_workflow_selects_only_app_for_signed_mode_and_rejects_unknown_mode(self):
		workflow = (ROOT / '.github/workflows/release.yml').read_text()
		step = workflow.split('      - name: Select macOS distribution mode\n', 1)[1].split('\n      - ', 1)[0]
		script = '\n'.join(line[10:] for line in step.split('        run: |\n', 1)[1].splitlines())
		for target, arch in (('aarch64-apple-darwin', 'aarch64'), ('x86_64-apple-darwin', 'x64')):
			for mode, formats in (('unsigned', 'app,dmg'), ('developer-id', 'app'), ('invalid', None)):
				with self.subTest(target=target, mode=mode), tempfile.TemporaryDirectory() as temporary:
					output = pathlib.Path(temporary) / 'output'
					result = subprocess.run(['bash', '-e', '-o', 'pipefail', '-c',
						script.replace('${{ matrix.target }}', target)], capture_output=True, text=True,
						env={**os.environ, 'TESTD_MACOS_DISTRIBUTION': mode, 'GITHUB_OUTPUT': str(output)}, timeout=10)
					if formats is None:
						self.assertNotEqual(result.returncode, 0)
						self.assertFalse(output.exists())
					else:
						self.assertEqual(result.returncode, 0, result.stderr)
						self.assertEqual(output.read_text(), f'mode={mode}\nformats={formats}\narch={arch}\n')

	def test_signed_notes_limit_the_claim_to_macos_desktop_artifacts(self):
		version = release.tomllib.loads((ROOT / 'Cargo.toml').read_text())['package']['version']
		with patch.object(sys, 'argv', ['release.py', 'release-notes', version,
				'--macos-distribution', 'developer-id']), redirect_stdout(io.StringIO()) as output:
			release.main()
		text = output.getvalue()
		self.assertIn('app and DMG are Developer ID signed, notarized, and stapled', text)
		self.assertIn('macOS CLI archive is not Developer ID signed', text)
		self.assertIn('Windows artifacts are unsigned', text)
		self.assertNotIn('Unsigned distribution: macOS', text)
		self.assertNotIn('optional macOS ad-hoc', text)


if __name__ == '__main__':
	unittest.main()
