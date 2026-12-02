"""Packaging contracts for the Windows GUI uninstaller; never installs or changes OS state."""

import pathlib
import re
import tomllib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]


class WindowsUninstallPackagingTests(unittest.TestCase):
	@classmethod
	def setUpClass(cls):
		manifest = tomllib.loads((ROOT / 'crates/testd-gui/Cargo.toml').read_text())
		cls.packager = manifest['package']['metadata']['packager']
		cls.template_path = ROOT / 'crates/testd-gui' / cls.packager['nsis']['template']
		cls.template = cls.template_path.read_text()

	def function(self, name):
		match = re.search(r'^Function ' + re.escape(name) + r'\n(.*?)^FunctionEnd$', self.template, re.M | re.S)
		self.assertIsNotNone(match, name)
		return match[1]

	def uninstall_section(self):
		return self.template.split('Section Uninstall\n', 1)[1].split('SectionEnd', 1)[0]

	def test_config_uses_the_owned_template_and_bundles_its_license(self):
		self.assertEqual(self.template_path.resolve(), ROOT / 'packaging/windows/installer.nsi')
		self.assertEqual(self.packager['nsis']['installer-mode'], 'currentUser')
		self.assertNotIn('appdata-paths', self.packager['nsis'])
		self.assertIn('cargo-packager 0.11.8', self.template)
		license = next(resource for resource in self.packager['resources']
			if resource['target'] == 'licenses/cargo-packager-MIT.txt')
		text = (ROOT / 'crates/testd-gui' / license['src']).read_text()
		self.assertIn('CrabNebula Ltd.', text)
		self.assertIn('Permission is hereby granted', text)

	def test_interactive_cleanup_defaults_to_keep_profile_and_purge_is_separate(self):
		initialize = self.function('un.onInit')
		self.assertIn('StrCpy $TestdCleanup 1', initialize)
		self.assertIn('StrCpy $TestdPurge 0', initialize)
		show = self.function('un.CleanupShow')
		self.assertIn('Remove owned .test DNS rules and trusted roots', show)
		self.assertIn('Keep DNS rules and trusted roots', show)
		self.assertIn("Also permanently delete this user's Testd profile", show)
		self.assertIn('${NSD_SetState} $TestdPurgeCheckbox $TestdPurge', show)
		change = self.function('un.CleanupChanged')
		self.assertIn('StrCpy $TestdPurge 0', change)
		self.assertIn('${NSD_Uncheck} $TestdPurgeCheckbox', change)
		leave = self.function('un.CleanupLeave')
		self.assertLess(leave.index('StrCmp $TestdCleanup 1'), leave.index('${NSD_GetState} $TestdPurgeCheckbox'))
		self.assertLess(self.template.index('UninstPage custom un.CleanupShow un.CleanupLeave'),
			self.template.index('!insertmacro MUI_UNPAGE_INSTFILES'))
		self.assertNotRegex(self.template, r'(?i)\bRMDir\s+/r\b')
		self.assertNotIn('appdata_paths', self.template)

	def test_cleanup_failure_aborts_before_any_file_or_registry_deletion(self):
		section = self.uninstall_section()
		first_deletion = re.search(r'\bDelete(?:RegKey|RegValue)?\b', section).start()
		self.assertLess(section.index('Call un.RequireAppStopped'), section.index('Call un.RunCleanup'))
		self.assertLess(section.index('Call un.RunCleanup'), first_deletion)
		cleanup = self.function('un.RunCleanup')
		self.assertTrue(cleanup.lstrip().startswith('StrCmp $TestdCleanup 1 0 cleanup_done'))
		self.assertIn('IfErrors cleanup_failed', cleanup)
		self.assertIn('StrCmp $0 0 cleanup_done', cleanup)
		failure = cleanup.split('cleanup_failed:', 1)[1].split('cleanup_done:', 1)[0]
		self.assertIn('SetErrorLevel 2', failure)
		self.assertIn('Abort ', failure)
		commands = re.findall(r"ExecWait '([^']+)' \$0", cleanup)
		self.assertEqual(commands, [
			'"$INSTDIR\\${MAINBINARYNAME}.exe" --uninstall-cleanup',
			'"$INSTDIR\\${MAINBINARYNAME}.exe" --uninstall-cleanup --purge',
		])

	def test_handler_removal_checks_the_current_command_at_runtime(self):
		section = self.uninstall_section()
		self.assertNotIn('!if $R7', self.template)
		self.assertRegex(section, r'(?m)^\s*ReadRegStr \$R7 SHCTX '
			r'"Software\\Classes\\testd\\shell\\open\\command" ""\n'
			r'\s*StrCmpS \$R7 "\$\\"\$INSTDIR\\\$\{MAINBINARYNAME\}\.exe\$\\" '
			r'\$\\"%1\$\\"" 0 testd_handler_kept\n'
			r'\s*ClearErrors\n\s*DeleteRegKey SHCTX "Software\\Classes\\testd"\n'
			r'\s*IfErrors testd_registration_failed\n\s*testd_handler_kept:')
		self.assertEqual(section.count('DeleteRegKey SHCTX "Software\\Classes\\testd"'), 1)
		login = section.split('testd_handler_kept:', 1)[1].split('testd_login_kept:', 1)[0]
		self.assertIn('StrCmp $TestdReplacement 1 testd_login_kept', login)
		self.assertIn('StrCmpS $R7', login)
		self.assertIn('0 testd_login_kept', login)

	def test_upgrade_and_unattended_callers_keep_integration_and_profile(self):
		self.assertIn("ExecWait '$R1 /P /UPDATE _?=$4' $0", self.template)
		initialize = self.function('un.onInit')
		for flag in ('/P', '/UPDATE'):
			self.assertIn('${GetOptions} $R0 "' + flag + '" $R1', initialize)
		self.assertIn('IfSilent 0 +2\n\t\tStrCpy $TestdUnattended 1', initialize)
		self.assertIn('StrCmp $TestdUnattended 1 0 +2\n\t\tStrCpy $TestdCleanup 0', initialize)
		self.assertNotIn('Exec', initialize)
		self.assertIn('StrCmp $TestdUnattended 1', self.function('un.SkipConfirmIfUnattended'))
		self.assertIn('StrCmp $TestdUnattended 1', self.function('un.CleanupShow'))
		self.assertNotIn('"/PURGE"', self.template)

	def test_running_tray_is_reported_without_terminating_other_installations(self):
		stopped = self.function('un.RequireAppStopped')
		self.assertIn('FindProcess', stopped)
		self.assertIn('SetErrorLevel 2', stopped)
		self.assertIn('Abort ', stopped)
		self.assertNotIn('KillProcess', stopped)
		self.assertNotIn('CheckIfAppIsRunning', self.uninstall_section())

	def test_gui_entry_precedes_setup_and_uses_the_cli_cleanup_implementation(self):
		gui = (ROOT / 'crates/testd-gui/src/main.rs').read_text()
		main = gui.split('fn main() {', 1)[1].split('fn initial_activation', 1)[0]
		self.assertLess(main.index('windows_uninstall::run_if_requested()'), main.index('ssh_prompt::run_askpass()'))
		self.assertLess(main.index('windows_uninstall::run_if_requested()'), main.index('run()'))
		self.assertNotIn('display_error', main.split('ssh_prompt::run_askpass()', 1)[0])
		entry = (ROOT / 'crates/testd-gui/src/windows_uninstall.rs').read_text()
		self.assertIn('Some(testd_daemon::uninstall::run(local_data))', entry)
		cli = (ROOT / 'src/main.rs').read_text().split('fn uninstall(purge:', 1)[1]
		self.assertIn('testd_daemon::uninstall::{LocalDataAction, run}', cli)
		shared = (ROOT / 'crates/testd-daemon/src/uninstall.rs').read_text()
		self.assertIn('testd_setup::remove_windows_integration(tld, &pem)?;', shared)
		self.assertIn('let _locks = require_stopped(&dir)?;', shared)


if __name__ == '__main__':
	unittest.main()
