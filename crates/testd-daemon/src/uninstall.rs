/*! Ownership-checked system cleanup shared by the CLI and the Windows graphical uninstaller. */

use anyhow::Context;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalDataAction {
	Keep,
	Purge,
}

pub fn run(local_data: LocalDataAction) -> anyhow::Result<()> {
	require_owned_uninstall(std::env::consts::OS)?;
	let dir = testd_core::config::config_dir();
	#[cfg(windows)]
	let _locks = require_stopped(&dir)?;
	let config = load_uninstall_config()?;
	let tld = testd_core::config::host_tld();
	#[cfg(windows)]
	return finish_uninstall(local_data, &dir, || {
		let (pki_dir, pem) = read_uninstall_root(config.as_ref())?;
		eprintln!("removing Windows resolver and trust integration owned by this installation");
		testd_setup::remove_windows_integration(tld, &pem)?;
		disable_automatic_trust(&pki_dir, config.as_ref())
	});
	#[cfg(not(windows))]
	uninstall_with(
		local_data,
		&dir,
		|| {
			eprintln!("removing the OS resolver route for .{tld}");
			testd_setup::teardown_os_resolver(tld)
		},
		|| remove_trusted_root(config.as_ref()),
	)
}

/* Hold both instance locks through cleanup, including when one application has never been started. */
#[cfg(any(windows, test))]
fn require_stopped(directory: &std::path::Path) -> anyhow::Result<Vec<std::fs::File>> {
	use fs2::FileExt;

	let _directory = match testd_core::private_file::open_directory(directory) {
		Ok(directory) => directory,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
		Err(error) => return Err(error).context("cannot inspect the profile; left untouched"),
	};
	let mut locks = Vec::new();
	for name in ["tray.lock", "daemon.lock"] {
		let path = directory.join(name);
		let lock = match testd_core::private_file::open(&path) {
			Ok(lock) => lock,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
				match testd_core::private_file::create_new(&path) {
					Ok(lock) => lock,
					Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
						testd_core::private_file::open(&path)?
					},
					Err(error) => return Err(error).context("cannot reserve an uninstall instance lock"),
				}
			},
			Err(error) => return Err(error).with_context(|| format!("cannot inspect {}", path.display())),
		};
		lock.try_lock_exclusive()
			.context("Testd is running; exit the tray and stop any CLI host or service, then retry uninstall")?;
		locks.push(lock);
	}
	Ok(locks)
}

fn require_owned_uninstall(system: &str) -> anyhow::Result<()> {
	match system {
		"linux" | "macos" | "windows" => Ok(()),
		_ => anyhow::bail!("uninstall is not supported on {system}; system and local state were left untouched"),
	}
}

fn load_uninstall_config() -> anyhow::Result<Option<testd_core::config::HostConfig>> {
	let path = testd_core::config::config_path();
	match std::fs::symlink_metadata(&path) {
		Ok(_) => Ok(Some(
			testd_core::config::load_host_config()
				.context("cannot load the host configuration; system and local state were left untouched")?,
		)),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
	}
}

#[cfg(any(not(windows), test))]
fn uninstall_with(
	local_data: LocalDataAction,
	dir: &std::path::Path,
	remove_resolver: impl FnOnce() -> std::io::Result<()>,
	remove_certificate: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
	finish_uninstall(local_data, dir, || {
		let mut errors = Vec::new();
		if let Err(error) = remove_resolver() {
			errors.push(format!("resolver: {error}"));
		}
		if let Err(error) = remove_certificate() {
			errors.push(format!("certificate: {error:#}"));
		}
		if !errors.is_empty() {
			anyhow::bail!("{}", errors.join("\n  - "));
		}
		Ok(())
	})
}

fn finish_uninstall(
	local_data: LocalDataAction,
	dir: &std::path::Path,
	remove_integration: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
	let local_snapshot = match local_data {
		LocalDataAction::Keep => None,
		LocalDataAction::Purge => snapshot_local_data(dir)?,
	};
	if let Err(error) = remove_integration() {
		if matches!(local_data, LocalDataAction::Purge) {
			eprintln!("local data kept because system cleanup failed; fix the errors and run again");
		}
		anyhow::bail!("uninstall is incomplete:\n  - {error:#}");
	}
	if matches!(local_data, LocalDataAction::Purge)
		&& let Err(error) = remove_local_data(dir, local_snapshot)
	{
		anyhow::bail!("uninstall is incomplete:\n  - local data: {error:#}");
	}
	eprintln!("testd-owned system integration removed");
	if matches!(local_data, LocalDataAction::Keep) {
		eprintln!("local data kept in {}; pass --purge to remove it", dir.display());
	}
	Ok(())
}

#[cfg(any(not(windows), test))]
fn remove_trusted_root(config: Option<&testd_core::config::HostConfig>) -> anyhow::Result<()> {
	let (pki_dir, pem) = read_uninstall_root(config)?;
	eprintln!("removing the trusted root {}", pki_dir.join("root.crt").display());
	testd_setup::untrust_root(&pem)?;
	disable_automatic_trust(&pki_dir, config)
}

fn read_uninstall_root(
	config: Option<&testd_core::config::HostConfig>,
) -> anyhow::Result<(std::path::PathBuf, String)> {
	let pki_dir = config
		.map(|config| config.pki_dir.clone())
		.unwrap_or_else(|| testd_core::config::config_dir().join("pki"));
	let path = pki_dir.join("root.crt");
	let pem = match testd_core::private_file::read_to_string(&path) {
		Ok(pem) => pem,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
			anyhow::bail!("{} is missing; cannot identify the trusted root, so trust was not removed", path.display())
		},
		Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
	};
	Ok((pki_dir, pem))
}

fn disable_automatic_trust(
	pki_dir: &std::path::Path,
	config: Option<&testd_core::config::HostConfig>,
) -> anyhow::Result<()> {
	if pki_dir.exists() || config.is_some() {
		crate::health::set_auto_trust(pki_dir, false)?;
	}
	Ok(())
}

fn snapshot_local_data(dir: &std::path::Path) -> anyhow::Result<Option<std::fs::File>> {
	match std::fs::symlink_metadata(dir) {
		Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {},
		Ok(_) => anyhow::bail!("{} is not a directory; left untouched", dir.display()),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
		Err(error) => return Err(error).with_context(|| format!("inspect {}", dir.display())),
	}
	/* Retain an open, non-redirected object so its file ID cannot be reused during cleanup. */
	let directory = testd_core::private_file::open_directory(dir)
		.with_context(|| format!("cannot safely open {}; left untouched", dir.display()))?;
	Ok(Some(directory))
}

fn remove_local_data(dir: &std::path::Path, snapshot: Option<std::fs::File>) -> anyhow::Result<()> {
	let current = match testd_core::private_file::open_directory(dir) {
		Ok(directory) => Some(directory),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
		Err(error) => return Err(error).with_context(|| format!("cannot verify {}; left untouched", dir.display())),
	};
	let directory = match (snapshot, current) {
		(None, None) => return Ok(()),
		(Some(directory), Some(current)) if testd_core::private_file::same_file(&directory, &current)? => directory,
		_ => anyhow::bail!("{} changed during system cleanup; left untouched", dir.display()),
	};
	eprintln!("removing local data {}", dir.display());
	let result = std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()));
	drop(directory);
	result
}

#[cfg(test)]
mod uninstall_tests {
	use super::*;
	use std::cell::RefCell;
	use std::path::PathBuf;

	fn local_state() -> (tempfile::TempDir, PathBuf) {
		let fixture = tempfile::tempdir().unwrap();
		let dir = fixture.path().join("testd");
		std::fs::create_dir(&dir).unwrap();
		std::fs::write(dir.join("data"), "preserve until cleanup succeeds").unwrap();
		(fixture, dir)
	}

	#[test]
	fn windows_cleanup_refuses_either_live_instance_and_preserves_files() {
		use fs2::FileExt;

		for name in ["tray.lock", "daemon.lock"] {
			let (_fixture, dir) = local_state();
			let path = dir.join(name);
			let running = std::fs::File::create(&path).unwrap();
			running.try_lock_exclusive().unwrap();
			let error = require_stopped(&dir).unwrap_err().to_string();
			assert!(error.contains("Testd is running"), "{error}");
			assert!(dir.join("data").is_file());
			drop(running);
			let guards = require_stopped(&dir).unwrap();
			assert_eq!(guards.len(), 2);
			let other = std::fs::File::open(&path).unwrap();
			assert!(other.try_lock_exclusive().is_err());
			drop(guards);
			other.try_lock_exclusive().unwrap();
		}
	}

	#[test]
	fn windows_cleanup_reserves_missing_instance_locks_until_it_finishes() {
		use fs2::FileExt;

		let (_fixture, dir) = local_state();
		let guards = require_stopped(&dir).unwrap();
		assert_eq!(guards.len(), 2);
		for name in ["tray.lock", "daemon.lock"] {
			let other = testd_core::private_file::open(&dir.join(name)).unwrap();
			assert!(other.try_lock_exclusive().is_err());
		}
		drop(guards);
		assert_eq!(require_stopped(&dir).unwrap().len(), 2);
	}

	#[test]
	fn windows_cleanup_lock_check_does_not_create_a_profile() {
		let fixture = tempfile::tempdir().unwrap();
		let missing = fixture.path().join("missing");
		assert!(require_stopped(&missing).unwrap().is_empty());
		assert!(!missing.exists());
	}

	#[test]
	fn platforms_without_ownership_guards_cannot_uninstall() {
		assert!(require_owned_uninstall("linux").is_ok());
		assert!(require_owned_uninstall("macos").is_ok());
		assert!(require_owned_uninstall("windows").is_ok());
		let error = require_owned_uninstall("freebsd").unwrap_err().to_string();
		assert!(error.contains("left untouched"), "{error}");
	}

	#[test]
	fn windows_cleanup_failure_keeps_ca_and_ownership_id_for_retry() {
		let (_fixture, dir) = local_state();
		std::fs::create_dir(dir.join("pki")).unwrap();
		let files = [
			("pki/root.crt", "local public CA"),
			("pki/root.key", "local private CA"),
			("system-ownership-id", "installation identity"),
		];
		for (path, content) in files {
			std::fs::write(dir.join(path), content).unwrap();
		}
		let error = finish_uninstall(LocalDataAction::Purge, &dir, || anyhow::bail!("cancelled or ownership conflict"))
			.unwrap_err();
		assert!(error.to_string().contains("uninstall is incomplete"));
		finish_uninstall(LocalDataAction::Keep, &dir, || Ok(())).unwrap();
		for (path, content) in files {
			assert_eq!(std::fs::read_to_string(dir.join(path)).unwrap(), content);
		}
	}

	#[test]
	fn profile_purge_preserves_an_external_pki_directory() {
		let (fixture, dir) = local_state();
		let external = fixture.path().join("external-pki");
		std::fs::create_dir(&external).unwrap();
		std::fs::write(external.join("root.key"), "keep external CA").unwrap();
		finish_uninstall(LocalDataAction::Purge, &dir, || Ok(())).unwrap();
		assert!(!dir.exists());
		assert_eq!(std::fs::read_to_string(external.join("root.key")).unwrap(), "keep external CA");
	}

	#[test]
	fn bare_uninstall_keeps_local_data() {
		let (_fixture, dir) = local_state();
		let calls = RefCell::new(Vec::new());
		uninstall_with(
			LocalDataAction::Keep,
			&dir,
			|| {
				calls.borrow_mut().push("resolver");
				Ok(())
			},
			|| {
				calls.borrow_mut().push("certificate");
				Ok(())
			},
		)
		.unwrap();
		assert_eq!(*calls.borrow(), ["resolver", "certificate"]);
		assert_eq!(std::fs::read_to_string(dir.join("data")).unwrap(), "preserve until cleanup succeeds");
	}

	#[test]
	fn purge_removes_local_data_after_both_cleanups() {
		let (_fixture, dir) = local_state();
		let calls = RefCell::new(Vec::new());
		uninstall_with(
			LocalDataAction::Purge,
			&dir,
			|| {
				assert!(dir.join("data").exists());
				calls.borrow_mut().push("resolver");
				Ok(())
			},
			|| {
				assert!(dir.join("data").exists());
				calls.borrow_mut().push("certificate");
				Ok(())
			},
		)
		.unwrap();
		assert_eq!(*calls.borrow(), ["resolver", "certificate"]);
		assert!(!dir.exists());
	}

	#[test]
	fn failed_cleanups_report_both_errors_and_keep_local_data() {
		let (_fixture, dir) = local_state();
		let error = uninstall_with(
			LocalDataAction::Purge,
			&dir,
			|| Err(std::io::Error::other("resolver failure")),
			|| anyhow::bail!("certificate failure"),
		)
		.unwrap_err()
		.to_string();
		assert!(error.contains("resolver: resolver failure"), "{error}");
		assert!(error.contains("certificate: certificate failure"), "{error}");
		assert!(dir.join("data").is_file());
	}

	#[test]
	fn missing_root_certificate_prevents_purge() {
		let (_fixture, dir) = local_state();
		let mut config: testd_core::config::HostConfig = serde_json::from_str("{}").unwrap();
		config.pki_dir = dir.join("pki");
		let error = uninstall_with(LocalDataAction::Purge, &dir, || Ok(()), || remove_trusted_root(Some(&config)))
			.unwrap_err()
			.to_string();
		assert!(error.contains("missing") && error.contains("trust was not removed"), "{error}");
		assert!(dir.join("data").is_file());
	}

	#[test]
	fn purge_refuses_a_directory_created_during_cleanup() {
		let fixture = tempfile::tempdir().unwrap();
		let dir = fixture.path().join("testd");
		let error = uninstall_with(
			LocalDataAction::Purge,
			&dir,
			|| {
				std::fs::create_dir(&dir)?;
				std::fs::write(dir.join("data"), "unrelated data")?;
				Ok(())
			},
			|| Ok(()),
		)
		.unwrap_err()
		.to_string();
		assert!(error.contains("changed during system cleanup"), "{error}");
		assert_eq!(std::fs::read_to_string(dir.join("data")).unwrap(), "unrelated data");
	}

	#[test]
	fn purge_refuses_a_directory_replaced_during_cleanup() {
		let (fixture, dir) = local_state();
		let original = fixture.path().join("original");
		let replacement = fixture.path().join("replacement");
		std::fs::create_dir(&replacement).unwrap();
		std::fs::write(replacement.join("data"), "unrelated data").unwrap();
		let error = uninstall_with(
			LocalDataAction::Purge,
			&dir,
			|| {
				std::fs::rename(&dir, &original)?;
				std::fs::rename(&replacement, &dir)?;
				Ok(())
			},
			|| Ok(()),
		)
		.unwrap_err()
		.to_string();
		assert!(error.contains("changed during system cleanup"), "{error}");
		assert_eq!(std::fs::read_to_string(original.join("data")).unwrap(), "preserve until cleanup succeeds");
		assert_eq!(std::fs::read_to_string(dir.join("data")).unwrap(), "unrelated data");
	}

	#[cfg(unix)]
	#[test]
	fn purge_refuses_a_symlinked_config_directory() {
		let fixture = tempfile::tempdir().unwrap();
		let target = fixture.path().join("outside");
		std::fs::create_dir(&target).unwrap();
		std::fs::write(target.join("data"), "keep").unwrap();
		let dir = fixture.path().join("testd");
		std::os::unix::fs::symlink(&target, &dir).unwrap();
		let calls = RefCell::new(Vec::new());
		let error = uninstall_with(
			LocalDataAction::Purge,
			&dir,
			|| {
				calls.borrow_mut().push("resolver");
				Ok(())
			},
			|| {
				calls.borrow_mut().push("certificate");
				Ok(())
			},
		)
		.unwrap_err()
		.to_string();
		assert!(error.contains("left untouched"), "{error}");
		assert!(calls.borrow().is_empty());
		assert!(std::fs::symlink_metadata(&dir).unwrap().is_symlink());
		assert_eq!(std::fs::read_to_string(target.join("data")).unwrap(), "keep");
	}
}
