/*! Private installer entry point: no tray activation, daemon startup, or setup side effects. */

use std::ffi::OsString;

use testd_daemon::uninstall::LocalDataAction;

fn request(arguments: &[OsString]) -> anyhow::Result<Option<LocalDataAction>> {
	if arguments.first().is_none_or(|argument| argument != "--uninstall-cleanup") {
		return Ok(None);
	}
	match &arguments[1..] {
		[] => Ok(Some(LocalDataAction::Keep)),
		[argument] if argument == "--purge" => Ok(Some(LocalDataAction::Purge)),
		_ => anyhow::bail!("expected --uninstall-cleanup with an optional --purge"),
	}
}

#[cfg(windows)]
pub fn run_if_requested() -> Option<anyhow::Result<()>> {
	match request(&std::env::args_os().skip(1).collect::<Vec<_>>()) {
		Ok(None) => None,
		Ok(Some(local_data)) => Some(testd_daemon::uninstall::run(local_data)),
		Err(error) => Some(Err(error)),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn installer_cleanup_is_explicit_and_profile_purge_is_separate() {
		let arguments = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
		for values in [vec![], vec!["testd://fix/certificate"], vec!["--purge"]] {
			assert_eq!(request(&arguments(&values)).unwrap(), None);
		}
		assert_eq!(request(&arguments(&["--uninstall-cleanup"])).unwrap(), Some(LocalDataAction::Keep));
		assert_eq!(request(&arguments(&["--uninstall-cleanup", "--purge"])).unwrap(), Some(LocalDataAction::Purge));
		for values in [
			vec!["--uninstall-cleanup", "--quiet"],
			vec!["--uninstall-cleanup", "--purge", "--purge"],
			vec!["--uninstall-cleanup", "testd://fix/resolver"],
		] {
			assert!(request(&arguments(&values)).is_err());
		}
	}
}
