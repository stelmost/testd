#!/usr/bin/env python3
"""Sign and verify macOS app/DMG distribution. The sign command submits to Apple."""

import argparse
import base64
import binascii
import contextlib
import hashlib
import json
import os
import pathlib
import platform
import plistlib
import re
import secrets
import shutil
import subprocess
import tempfile
import uuid

ROOT = pathlib.Path(__file__).resolve().parents[1]
IDENTIFIER = 'dev.testd.host'
SECRET_NAMES = (
	'TESTD_MACOS_CERTIFICATE_P12_BASE64', 'TESTD_MACOS_CERTIFICATE_PASSWORD',
	'TESTD_MACOS_NOTARY_KEY_BASE64', 'TESTD_MACOS_NOTARY_KEY_ID', 'TESTD_MACOS_NOTARY_ISSUER_ID',
)
MACHO_HEADERS = {
	b'\xfe\xed\xfa\xce', b'\xce\xfa\xed\xfe', b'\xfe\xed\xfa\xcf', b'\xcf\xfa\xed\xfe',
	b'\xca\xfe\xba\xbe', b'\xbe\xba\xfe\xca', b'\xca\xfe\xba\xbf', b'\xbf\xba\xfe\xca',
}


def run(command, timeout=120):
	"""Keep passwords and native diagnostic output out of logs and exception messages."""
	environment = {name: value for name, value in os.environ.items() if name not in SECRET_NAMES}
	try:
		result = subprocess.run([str(value) for value in command], capture_output=True, text=True,
			env=environment, timeout=timeout)
	except (OSError, subprocess.TimeoutExpired):
		raise RuntimeError(f'{command[0]} could not complete; native arguments and output withheld') from None
	if result.returncode:
		raise RuntimeError(f'{command[0]} failed with exit {result.returncode}; '
			'native arguments and output withheld')
	return result


def require_macos():
	if platform.system() != 'Darwin':
		raise ValueError('macOS distribution signing and verification require a native Mac')
	for tool in ('codesign', 'xcrun', 'ditto', 'hdiutil', 'spctl', 'security'):
		if not shutil.which(tool):
			raise ValueError(f'missing macOS tool: {tool}')


def validate_team(team_id):
	if not re.fullmatch(r'[A-Z0-9]{10}', team_id or ''):
		raise ValueError('expected Apple Team ID must contain 10 uppercase letters or digits')


def fresh_path(path):
	if path.exists() or path.is_symlink():
		raise FileExistsError(f'{path}: retain existing artifacts and use a fresh path')


def private_file(path, value):
	with path.open('xb') as target:
		path.chmod(0o600)
		target.write(value)


def ci_material():
	values = {name: os.environ.get(name, '') for name in SECRET_NAMES}
	missing = [name for name, value in values.items() if not value.strip()]
	if missing:
		raise ValueError('missing secret references: ' + ', '.join(missing))
	try:
		certificate = base64.b64decode(values[SECRET_NAMES[0]].strip(), validate=True)
		key = base64.b64decode(values[SECRET_NAMES[2]].strip(), validate=True)
	except (ValueError, binascii.Error):
		raise ValueError('certificate and notary key secret references must contain valid base64') from None
	if not certificate or not key:
		raise ValueError('certificate and notary key must not be empty')
	return values, certificate, key


@contextlib.contextmanager
def ci_credentials():
	values, certificate, key = ci_material()
	with tempfile.TemporaryDirectory(prefix='testd-macos-credentials-') as temporary:
		directory = pathlib.Path(temporary)
		certificate_path = directory / 'developer-id.p12'
		key_path = directory / 'notary.p8'
		keychain = directory / 'signing.keychain-db'
		private_file(certificate_path, certificate)
		private_file(key_path, key)
		password = secrets.token_urlsafe(32)
		run(['security', 'create-keychain', '-p', password, keychain])
		try:
			run(['security', 'set-keychain-settings', '-lut', '21600', keychain])
			run(['security', 'unlock-keychain', '-p', password, keychain])
			run(['security', 'import', certificate_path, '-k', keychain,
				'-P', values['TESTD_MACOS_CERTIFICATE_PASSWORD'], '-T', '/usr/bin/codesign'])
			run(['security', 'set-key-partition-list', '-S', 'apple-tool:,apple:,codesign:',
				'-s', '-k', password, keychain])
			yield keychain, ['--key', key_path, '--key-id', values['TESTD_MACOS_NOTARY_KEY_ID'],
				'--issuer', values['TESTD_MACOS_NOTARY_ISSUER_ID']]
		finally:
			run(['security', 'delete-keychain', keychain])


@contextlib.contextmanager
def credentials(args):
	if args.ci_credentials:
		if args.keychain or args.notary_profile:
			raise ValueError('--ci-credentials cannot be combined with local keychain references')
		with ci_credentials() as value:
			yield value
	else:
		if not args.keychain or not args.notary_profile:
			raise ValueError('provide both --keychain and --notary-profile, or use --ci-credentials')
		yield args.keychain, ['--keychain-profile', args.notary_profile, '--keychain', args.keychain]


def bundle_metadata(app, version):
	if app.is_symlink() or not app.is_dir() or app.name != 'Testd.app':
		raise ValueError(f'expected a real Testd.app directory: {app}')
	with (app / 'Contents/Info.plist').open('rb') as source:
		info = plistlib.load(source)
	if info.get('CFBundleIdentifier') != IDENTIFIER or info.get('CFBundleShortVersionString') != version:
		raise ValueError('app bundle identifier or version does not match this release')
	if info.get('CFBundleExecutable') != 'testd-gui' or not (app / 'Contents/MacOS/testd-gui').is_file():
		raise ValueError('app does not contain the expected testd-gui executable')
	privacy = app / 'Contents/Resources/PrivacyInfo.xcprivacy'
	if privacy.read_bytes() != (ROOT / 'packaging/macos/PrivacyInfo.xcprivacy').read_bytes():
		raise ValueError('app privacy manifest does not match the release source')


def nested_code(app):
	paths = []
	for path in app.rglob('*'):
		if path.is_symlink():
			continue
		if path.is_dir() and path.suffix in ('.framework', '.app', '.xpc', '.appex'):
			paths.append(path)
		elif path.is_file():
			with path.open('rb') as source:
				if source.read(4) in MACHO_HEADERS:
					paths.append(path)
	return sorted(paths, key=lambda path: (-len(path.parts), str(path)))


def signature_metadata(path, team_id):
	result = run(['codesign', '--display', '--verbose=4', path])
	metadata = result.stdout + result.stderr
	if f'TeamIdentifier={team_id}' not in metadata.splitlines():
		raise ValueError(f'{path.name}: signature has an unexpected or absent Apple Team ID')
	if not re.search(r'^Authority=Developer ID Application: .+', metadata, re.MULTILINE):
		raise ValueError(f'{path.name}: a Developer ID Application signature is required')
	timestamp = re.search(r'^Timestamp=(.+)$', metadata, re.MULTILINE)
	if not timestamp or timestamp[1].strip().lower() in ('', 'none', 'not set'):
		raise ValueError(f'{path.name}: a secure signing timestamp is required')
	return metadata


def verify_signature(path, team_id):
	run(['codesign', '--verify', '--strict', '--verbose=2', path])
	return signature_metadata(path, team_id)


def verify_hardened_code(path, team_id):
	run(['codesign', '--verify', '--deep', '--strict', '--verbose=2', path])
	metadata = signature_metadata(path, team_id)
	if not re.search(r'^CodeDirectory .*\(.*\bruntime\b.*\)', metadata, re.MULTILINE):
		raise ValueError(f'{path.name}: hardened runtime is required')


def assess(path, assessment_type):
	command = ['spctl', '--assess', '--type', assessment_type, '--verbose=4']
	if assessment_type == 'open':
		command += ['--context', 'context:primary-signature']
	result = run([*command, path])
	if 'source=Notarized Developer ID' not in (result.stdout + result.stderr).splitlines():
		raise ValueError(f'{path.name}: Gatekeeper did not identify Notarized Developer ID')


def verify_app(app, version, team_id):
	bundle_metadata(app, version)
	for path in [*nested_code(app), app]:
		verify_hardened_code(path, team_id)
	run(['xcrun', 'stapler', 'validate', app])
	assess(app, 'execute')


def notarize(path, notary):
	result = run(['xcrun', 'notarytool', 'submit', path, *notary,
		'--wait', '--timeout', '20m', '--output-format', 'json'], timeout=1260)
	try:
		value = json.loads(result.stdout)
		submission_id = str(uuid.UUID(value['id']))
		status = value['status']
		if status not in ('Accepted', 'Invalid', 'In Progress'):
			raise ValueError('unknown status')
	except (ValueError, TypeError, KeyError, AttributeError):
		raise ValueError('Apple notarization was not Accepted with a submission ID; retain staging') from None
	if status != 'Accepted':
		raise ValueError(f'Apple notarization {submission_id} was not Accepted ({status}); retain staging')
	return {'id': submission_id, 'status': 'Accepted'}


def staple(path):
	run(['xcrun', 'stapler', 'staple', path])
	run(['xcrun', 'stapler', 'validate', path])


def file_digest(path):
	with path.open('rb') as source:
		return hashlib.file_digest(source, 'sha256').hexdigest()


def verify_dmg(dmg, version, team_id):
	validate_team(team_id)
	if dmg.is_symlink() or not dmg.is_file() or dmg.suffix != '.dmg':
		raise ValueError('expected a real .dmg file')
	verify_signature(dmg, team_id)
	run(['hdiutil', 'verify', dmg], timeout=300)
	run(['xcrun', 'stapler', 'validate', dmg])
	assess(dmg, 'open')
	with tempfile.TemporaryDirectory(prefix='testd-macos-verify-') as temporary:
		mount = pathlib.Path(temporary) / 'volume'
		mount.mkdir()
		run(['hdiutil', 'attach', '-readonly', '-nobrowse', '-noautoopen', '-mountpoint', mount, dmg], timeout=300)
		try:
			if sorted(path.name for path in mount.glob('*.app')) != ['Testd.app']:
				raise ValueError('DMG must contain exactly one Testd.app')
			verify_app(mount / 'Testd.app', version, team_id)
		finally:
			run(['hdiutil', 'detach', mount], timeout=120)


def signing_paths(args):
	paths = (args.dmg, args.record, args.work_dir)
	for path in paths:
		fresh_path(path)
		if path.resolve().is_relative_to(args.app.resolve()):
			raise ValueError('signing outputs must be outside the original app')
	if args.dmg.suffix != '.dmg' or args.dmg.resolve() == args.record.resolve():
		raise ValueError('DMG and record must be separate files, with a .dmg extension for the image')
	if any(path.resolve().is_relative_to(args.work_dir.resolve()) for path in (args.dmg, args.record)):
		raise ValueError('DMG and record must be outside the working directory')


def sign(args):
	if not re.fullmatch(r'[A-Fa-f0-9]{40}', args.identity or ''):
		raise ValueError('signing identity must be the 40-digit SHA-1 fingerprint of the Developer ID certificate')
	validate_team(args.team_id)
	bundle_metadata(args.app, args.version)
	signing_paths(args)
	with credentials(args) as (keychain, notary):
		args.work_dir.mkdir(parents=True)
		payload = args.work_dir / 'payload'
		payload.mkdir()
		app = payload / 'Testd.app'
		run(['ditto', args.app, app])
		options = ['--sign', args.identity, '--keychain', keychain, '--timestamp']
		for path in [*nested_code(app), app]:
			run(['codesign', '--force', '--options', 'runtime', *options, path])
		verify_hardened_code(app, args.team_id)
		archive = args.work_dir / 'Testd.zip'
		run(['ditto', '-c', '-k', '--keepParent', app, archive], timeout=300)
		app_notarization = notarize(archive, notary)
		staple(app)
		verify_app(app, args.version, args.team_id)
		(payload / 'Applications').symlink_to('/Applications', target_is_directory=True)
		args.dmg.parent.mkdir(parents=True, exist_ok=True)
		run(['hdiutil', 'create', '-volname', 'Testd', '-srcfolder', payload, '-format', 'UDZO', args.dmg], timeout=300)
		run(['codesign', *options, args.dmg])
		dmg_notarization = notarize(args.dmg, notary)
		staple(args.dmg)
		verify_dmg(args.dmg, args.version, args.team_id)
		record = {'distribution': 'developer-id', 'identifier': IDENTIFIER, 'version': args.version,
			'team_id': args.team_id, 'dmg_sha256': file_digest(args.dmg),
			'app_notarization': app_notarization, 'dmg_notarization': dmg_notarization}
		args.record.parent.mkdir(parents=True, exist_ok=True)
		with args.record.open('x', encoding='utf-8') as target:
			json.dump(record, target, indent=2)
			target.write('\n')


def verify(args):
	if args.record:
		record = json.loads(args.record.read_text(encoding='utf-8'))
		expected = {'distribution': 'developer-id', 'identifier': IDENTIFIER, 'version': args.version,
			'team_id': args.team_id, 'dmg_sha256': file_digest(args.dmg)}
		if any(record.get(name) != value for name, value in expected.items()):
			raise ValueError('distributed DMG does not match the signing record')
	verify_dmg(args.dmg, args.version, args.team_id)


def main():
	parser = argparse.ArgumentParser(description=__doc__)
	commands = parser.add_subparsers(dest='command', required=True)
	for name in ('sign', 'verify'):
		command = commands.add_parser(name)
		command.add_argument('--dmg', type=pathlib.Path, required=True)
		command.add_argument('--version', required=True)
		command.add_argument('--team-id', default=os.environ.get('TESTD_MACOS_TEAM_ID'))
		command.add_argument('--record', type=pathlib.Path, required=name == 'sign')
		if name == 'sign':
			command.add_argument('--app', type=pathlib.Path, required=True)
			command.add_argument('--work-dir', type=pathlib.Path, required=True)
			command.add_argument('--identity', default=os.environ.get('TESTD_MACOS_SIGNING_IDENTITY'))
			command.add_argument('--ci-credentials', action='store_true')
			command.add_argument('--keychain', type=pathlib.Path)
			command.add_argument('--notary-profile')
	args = parser.parse_args()
	try:
		require_macos()
		(sign if args.command == 'sign' else verify)(args)
	except (OSError, ValueError, RuntimeError, plistlib.InvalidFileException) as error:
		parser.exit(1, f'macOS distribution: {error}\n')
	print(f'Verified Developer ID distribution: {args.dmg}')


if __name__ == '__main__':
	main()
