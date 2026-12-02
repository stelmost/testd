/* Set TESTD_DEBIAN_CA_UPDATER=/usr/sbin/update-ca-certificates to exercise the native updater.
 * Every trust directory, hook directory and TMPDIR stays in the disposable fixture; no elevation is used.
 */

use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use super::*;

const ROOT: &str = include_str!("fixtures/isrg-root-x2.pem");
const INPUT: &str = concat!("installation-a\n", include_str!("fixtures/isrg-root-x2.pem"));

struct DebianTrust {
	_directory: tempfile::TempDir,
	base: PathBuf,
	anchor: PathBuf,
	bundle: PathBuf,
	certificates: PathBuf,
	reload: String,
}

fn execute(script: &str, input: &[u8], temporary: &Path) -> Output {
	let mut child = Command::new("timeout")
		.args(["20s", "sh", "-c", script])
		.env("TMPDIR", temporary)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	child.stdin.take().unwrap().write_all(input).unwrap();
	child.wait_with_output().unwrap()
}

fn assert_success(output: &Output) {
	assert!(
		output.status.success(),
		"{:?}\n{}\n{}",
		output.status,
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr),
	);
}

impl DebianTrust {
	fn new() -> Self {
		let directory = tempfile::tempdir().unwrap();
		let base = directory.path().join("trust ' fixture");
		for name in ["anchors", "system", "certs", "temporary"] {
			std::fs::create_dir_all(base.join(name)).unwrap();
		}
		std::fs::create_dir(directory.path().join("hooks")).unwrap();
		std::fs::write(base.join("ca-certificates.conf"), "unrelated.crt\n").unwrap();
		let model = base.join("update.sh");
		std::fs::write(&model, include_str!("fixtures/debian-update-ca-certificates.sh")).unwrap();
		let updater = std::env::var_os("TESTD_DEBIAN_CA_UPDATER")
			.map(|path| shell_quote(&path.to_string_lossy()))
			.unwrap_or_else(|| format!("sh {}", shell_quote(&model.to_string_lossy())));
		let mut reload = format!("printf 'update\\n' >> {}\n{updater}", quote(&base.join("updates.log")));
		for (option, path) in [
			("--certsconf", base.join("ca-certificates.conf")),
			("--certsdir", base.join("system")),
			("--localcertsdir", base.join("anchors")),
			("--etccertsdir", base.join("certs")),
			("--hooksdir", directory.path().join("hooks")),
		] {
			reload.push_str(&format!(" {option} {}", quote(&path)));
		}
		let fixture = Self {
			anchor: base.join("anchors/testd-root.crt"),
			bundle: base.join("certs/ca-certificates.crt"),
			certificates: base.join("certs"),
			_directory: directory,
			base,
			reload,
		};
		fixture.create_unrelated_root();
		assert_success(&fixture.execute(&fixture.reload, b""));
		fixture
	}

	fn create_unrelated_root(&self) {
		let output = Command::new("timeout")
			.args(["20s", "openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1"])
			.args(["-nodes", "-subj", "/CN=Unrelated fixture CA", "-days", "1", "-keyout"])
			.arg(self.base.join("unrelated.key"))
			.arg("-out")
			.arg(self.base.join("system/unrelated.crt"))
			.output()
			.unwrap();
		assert_success(&output);
	}

	fn layout<'a>(&'a self, reload: &'a str) -> TrustLayout<'a> {
		TrustLayout {
			directory: self.anchor.parent().unwrap().to_str().unwrap(),
			anchor: self.anchor.to_str().unwrap(),
			bundle: self.bundle.to_str().unwrap(),
			links_directory: Some(self.certificates.to_str().unwrap()),
			reload,
		}
	}

	fn execute(&self, script: &str, input: &[u8]) -> Output {
		execute(script, input, &self.base.join("temporary"))
	}

	fn install(&self) {
		assert_success(&self.execute(&trust_install_script(&self.layout(&self.reload)), INPUT.as_bytes()));
		assert!(linux_bundle_contains_root(&self.layout(&self.reload), ROOT).unwrap());
		assert_eq!(std::fs::read_link(self.pem()).unwrap(), self.anchor);
		/* Existing installations have this same two-line receipt. */
		assert_eq!(std::fs::read_to_string(self.marker()).unwrap().lines().count(), 2);
		assert!(!self.hash_links().is_empty());
	}

	fn remove(&self, reload: &str) -> Output {
		self.execute(&trust_remove_script(&self.layout(reload)), INPUT.as_bytes())
	}

	fn pem(&self) -> PathBuf {
		self.certificates.join("testd-root.pem")
	}

	fn marker(&self) -> PathBuf {
		trust_owner_marker(&self.layout(&self.reload))
	}

	fn hash_links(&self) -> Vec<PathBuf> {
		std::fs::read_dir(&self.certificates)
			.unwrap()
			.map(|entry| entry.unwrap())
			.filter(|entry| is_debian_hash_link(&entry.file_name()))
			.filter(|entry| std::fs::read_link(entry.path()).is_ok_and(|target| target == Path::new("testd-root.pem")))
			.map(|entry| entry.path())
			.collect()
	}

	fn assert_removed(&self) {
		require_linux_trust_removed(&self.layout(&self.reload), ROOT).unwrap();
		assert!(!system_entry_present(&self.marker()).unwrap());
	}
}

fn quote(path: &Path) -> String {
	shell_quote(&path.to_string_lossy())
}

#[test]
fn debian_cleanup_removes_owned_links_and_is_repeatable() {
	let fixture = DebianTrust::new();
	fixture.install();
	let unrelated = fixture.certificates.join("unrelated.pem");
	let unrelated_target = std::fs::read_link(&unrelated).unwrap();
	let unrelated_contents = std::fs::read(&unrelated).unwrap();
	let dangling = fixture.certificates.join("unrelated-dangling.pem");
	symlink("absent-unrelated.crt", &dangling).unwrap();
	let collision = fixture.certificates.join("deadbeef.7");
	symlink("unrelated-dangling.pem", &collision).unwrap();
	let absolute_hash = fixture.certificates.join("1234abcd.9");
	symlink(fixture.pem(), &absolute_hash).unwrap();
	let administrator_alias = fixture.certificates.join("keep-alias.pem");
	symlink(&fixture.anchor, &administrator_alias).unwrap();
	for _ in 0..2 {
		assert_success(&fixture.remove(&fixture.reload));
		fixture.assert_removed();
		assert!(!system_entry_present(&absolute_hash).unwrap());
		assert_eq!(std::fs::read_link(&unrelated).unwrap(), unrelated_target);
		assert_eq!(std::fs::read(&unrelated).unwrap(), unrelated_contents);
		assert_eq!(std::fs::read_link(&dangling).unwrap(), Path::new("absent-unrelated.crt"));
		assert_eq!(std::fs::read_link(&collision).unwrap(), Path::new("unrelated-dangling.pem"));
		assert_eq!(std::fs::read_link(&administrator_alias).unwrap(), fixture.anchor);
	}
	assert_eq!(
		std::fs::read_to_string(fixture.base.join("updates.log"))
			.unwrap()
			.lines()
			.count(),
		3
	);
}

#[test]
fn debian_cleanup_recovers_preexisting_dangling_links_with_an_owned_receipt() {
	let fixture = DebianTrust::new();
	fixture.install();
	let hashes = fixture.hash_links();
	std::fs::remove_file(&fixture.anchor).unwrap();
	assert_success(&fixture.execute(&fixture.reload, b""));
	assert!(!linux_bundle_contains_root(&fixture.layout(&fixture.reload), ROOT).unwrap());
	for link in hashes.iter().chain(std::iter::once(&fixture.pem())) {
		assert!(system_entry_present(link).unwrap());
		assert!(!link.exists(), "ordinary Debian updates leave the generated links dangling");
	}
	for _ in 0..2 {
		assert_success(&fixture.remove(&fixture.reload));
		fixture.assert_removed();
		assert!(hashes.iter().all(|link| !system_entry_present(link).unwrap()));
	}
}

#[test]
fn debian_cleanup_preserves_changed_anchor_targets() {
	for change in ["content", "replacement", "symlink", "permissions"] {
		let fixture = DebianTrust::new();
		fixture.install();
		let record = std::fs::read(fixture.marker()).unwrap();
		let bundle = std::fs::read(&fixture.bundle).unwrap();
		let hashes = fixture.hash_links();
		match change {
			"content" => std::fs::copy(fixture.base.join("system/unrelated.crt"), &fixture.anchor)
				.map(|_| ())
				.unwrap(),
			"replacement" | "symlink" => {
				let original = fixture.base.join("original.crt");
				std::fs::rename(&fixture.anchor, &original).unwrap();
				if change == "replacement" {
					std::fs::write(&fixture.anchor, ROOT).unwrap();
				} else {
					symlink(original, &fixture.anchor).unwrap();
				}
			},
			"permissions" => std::fs::set_permissions(&fixture.anchor, std::fs::Permissions::from_mode(0o600)).unwrap(),
			_ => unreachable!(),
		}
		let contents = std::fs::read(&fixture.anchor).unwrap();
		assert_eq!(fixture.remove(&fixture.reload).status.code(), Some(TRUST_ANCHOR_CONFLICT), "{change}");
		assert_eq!(std::fs::read(&fixture.anchor).unwrap(), contents);
		assert_eq!(std::fs::read(fixture.marker()).unwrap(), record);
		assert_eq!(std::fs::read(&fixture.bundle).unwrap(), bundle);
		assert!(
			hashes
				.iter()
				.all(|link| std::fs::read_link(link).unwrap() == Path::new("testd-root.pem"))
		);
	}
}

#[test]
fn debian_cleanup_preserves_unowned_anchors_and_leftover_links() {
	let fixture = DebianTrust::new();
	fixture.install();
	std::fs::remove_file(fixture.marker()).unwrap();
	let bundle = std::fs::read(&fixture.bundle).unwrap();
	let hashes = fixture.hash_links();
	for _ in 0..2 {
		assert_eq!(fixture.remove(&fixture.reload).status.code(), Some(TRUST_ANCHOR_CONFLICT));
		assert_eq!(std::fs::read_to_string(&fixture.anchor).unwrap(), ROOT);
		assert_eq!(std::fs::read(&fixture.bundle).unwrap(), bundle);
		assert!(!hashes.is_empty());
		assert!(hashes.iter().all(|link| link.exists()));
	}
	std::fs::remove_file(&fixture.anchor).unwrap();
	assert_success(&fixture.execute(&fixture.reload, b""));
	assert!(require_linux_trust_removed(&fixture.layout(&fixture.reload), ROOT).is_err());
	assert_eq!(fixture.remove(&fixture.reload).status.code(), Some(TRUST_ANCHOR_CONFLICT));
	assert!(system_entry_present(&fixture.pem()).unwrap());
	assert!(hashes.iter().all(|link| system_entry_present(link).unwrap()));
}

#[test]
fn debian_cleanup_preserves_conflicting_pem_entries() {
	for change in ["symlink", "dangling", "file"] {
		let fixture = DebianTrust::new();
		fixture.install();
		std::fs::remove_file(fixture.pem()).unwrap();
		match change {
			"symlink" => symlink(fixture.base.join("system/unrelated.crt"), fixture.pem()).unwrap(),
			"dangling" => symlink("unowned-absent.crt", fixture.pem()).unwrap(),
			"file" => std::fs::write(fixture.pem(), "administrator certificate").unwrap(),
			_ => unreachable!(),
		}
		let record = std::fs::read(fixture.marker()).unwrap();
		let bundle = std::fs::read(&fixture.bundle).unwrap();
		assert_eq!(fixture.remove(&fixture.reload).status.code(), Some(TRUST_ANCHOR_CONFLICT), "{change}");
		assert_eq!(std::fs::read_to_string(&fixture.anchor).unwrap(), ROOT);
		assert_eq!(std::fs::read(fixture.marker()).unwrap(), record);
		assert_eq!(std::fs::read(&fixture.bundle).unwrap(), bundle);
		match change {
			"symlink" => {
				assert_eq!(std::fs::read_link(fixture.pem()).unwrap(), fixture.base.join("system/unrelated.crt"))
			},
			"dangling" => assert_eq!(std::fs::read_link(fixture.pem()).unwrap(), Path::new("unowned-absent.crt")),
			"file" => assert_eq!(std::fs::read_to_string(fixture.pem()).unwrap(), "administrator certificate"),
			_ => unreachable!(),
		}
	}
}

#[test]
fn debian_cleanup_preserves_a_hash_link_retargeted_to_another_certificate() {
	let fixture = DebianTrust::new();
	fixture.install();
	let collision = fixture.hash_links().pop().unwrap();
	std::fs::remove_file(&collision).unwrap();
	symlink("unrelated.pem", &collision).unwrap();
	for _ in 0..2 {
		assert_success(&fixture.remove(&fixture.reload));
		fixture.assert_removed();
		assert_eq!(std::fs::read_link(&collision).unwrap(), Path::new("unrelated.pem"));
		assert!(collision.exists());
	}
}

#[test]
fn debian_cleanup_retains_the_receipt_until_the_bundle_is_verified() {
	for bundle_state in ["unchanged", "invalid", "unterminated"] {
		let fixture = DebianTrust::new();
		fixture.install();
		let record = std::fs::read(fixture.marker()).unwrap();
		match bundle_state {
			"unchanged" => {},
			"invalid" => std::fs::write(&fixture.bundle, "invalid trust bundle").unwrap(),
			"unterminated" => {
				let unrelated = std::fs::read_to_string(fixture.base.join("system/unrelated.crt")).unwrap();
				std::fs::write(&fixture.bundle, format!("{unrelated}-----BEGIN CERTIFICATE-----\nAAEC\n")).unwrap()
			},
			_ => unreachable!(),
		}
		assert!(!fixture.remove("true").status.success(), "{bundle_state}");
		assert!(!fixture.anchor.exists());
		assert!(!system_entry_present(&fixture.pem()).unwrap());
		assert_eq!(std::fs::read(fixture.marker()).unwrap(), record);
		assert_success(&fixture.remove(&fixture.reload));
		fixture.assert_removed();
	}
}

#[test]
fn debian_cleanup_retains_the_receipt_if_the_update_recreates_links() {
	let fixture = DebianTrust::new();
	fixture.install();
	let record = std::fs::read(fixture.marker()).unwrap();
	let reload = format!("{}\nln -s -- {} {}", fixture.reload, quote(&fixture.anchor), quote(&fixture.pem()));
	assert!(!fixture.remove(&reload).status.success());
	assert_eq!(std::fs::read(fixture.marker()).unwrap(), record);
	assert_eq!(std::fs::read_link(fixture.pem()).unwrap(), fixture.anchor);
	assert!(require_linux_trust_removed(&fixture.layout(&fixture.reload), ROOT).is_err());
	assert_success(&fixture.remove(&fixture.reload));
	fixture.assert_removed();
}

#[test]
fn debian_cleanup_preserves_a_receipt_changed_during_the_update() {
	for change in ["content", "replacement", "symlink"] {
		let fixture = DebianTrust::new();
		fixture.install();
		let marker = quote(&fixture.marker());
		let other = quote(&fixture.base.join("another.owner"));
		let replace = match change {
			"content" => format!("printf 'another owner\\n' > {marker}"),
			"replacement" => format!("mv -- {marker} {other}\nprintf 'another owner\\n' > {marker}"),
			"symlink" => format!("mv -- {marker} {other}\nln -s -- {other} {marker}"),
			_ => unreachable!(),
		};
		let reload = format!("{}\n{replace}", fixture.reload);
		assert_eq!(fixture.remove(&reload).status.code(), Some(TRUST_ANCHOR_CONFLICT), "{change}");
		assert!(system_entry_present(&fixture.marker()).unwrap());
	}
}

#[test]
fn debian_install_preserves_unowned_generated_links() {
	for name in ["testd-root.pem", "1234abcd.0"] {
		let fixture = DebianTrust::new();
		let link = fixture.certificates.join(name);
		let target = if name.ends_with(".pem") { fixture.anchor.clone() } else { PathBuf::from("testd-root.pem") };
		symlink(&target, &link).unwrap();
		let bundle = std::fs::read(&fixture.bundle).unwrap();
		let output = fixture.execute(&trust_install_script(&fixture.layout(&fixture.reload)), INPUT.as_bytes());
		assert_eq!(output.status.code(), Some(TRUST_ANCHOR_CONFLICT));
		assert_eq!(std::fs::read_link(&link).unwrap(), target);
		assert!(!fixture.anchor.exists());
		assert!(!fixture.marker().exists());
		assert_eq!(std::fs::read(&fixture.bundle).unwrap(), bundle);
	}
}
