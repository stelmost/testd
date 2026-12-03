//! CLI-level tests: idempotent init, the fixed TLD, doctor exit codes.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn testd_command(home: &Path, args: &[&str]) -> Command {
	let mut command = Command::new(env!("CARGO_BIN_EXE_testd"));
	command
		.args(args)
		.env("HOME", home)
		.env("APPDATA", home.join("AppData/Roaming"))
		.env("USERPROFILE", home)
		.current_dir(home)
		.env_remove("TESTD_HOSTS")
		.env_remove("TESTD_HOST")
		.env_remove("TESTD_TLD")
		.env_remove("TESTD_HOST_TLD")
		.env_remove("TESTD_CADDYFILE")
		.env_remove("TESTD_YES")
		.env_remove("TESTD_TOKEN")
		.env_remove("TESTD_TOKEN_PROFILE")
		.env_remove("TESTD_PROFILE");
	command
}

fn testd(home: &Path, args: &[&str]) -> Output {
	testd_command(home, args).output().expect("run testd")
}

#[cfg(target_os = "linux")]
fn fake_sudo(home: &Path) -> (std::ffi::OsString, std::path::PathBuf) {
	use std::os::unix::fs::PermissionsExt;

	let bin = home.join("bin");
	std::fs::create_dir(&bin).unwrap();
	let sudo = bin.join("sudo");
	std::fs::write(&sudo, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TESTD_SUDO_LOG\"\nexit 0\n").unwrap();
	std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o700)).unwrap();
	let path = std::env::join_paths(
		std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
	)
	.unwrap();
	(path, home.join("sudo.log"))
}

fn init(home: &Path) -> Output {
	testd(home, &["init", "--caddyfile", ""])
}

fn config_dir(home: &Path) -> std::path::PathBuf {
	if cfg!(windows) { home.join("AppData/Roaming/testd") } else { home.join(".config/testd") }
}

fn config(home: &Path) -> String {
	std::fs::read_to_string(config_dir(home).join("config.toml")).expect("config exists")
}

fn operator_secret(home: &Path) -> String {
	let table: toml::Table = toml::from_str(&config(home)).expect("config parses");
	table["host"]["secret"].as_str().expect("init writes [host] secret").to_owned()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn service_termination_stops_the_command_and_deregisters() {
	use std::process::Stdio;
	use std::time::Duration;
	use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
	use testd_core::protocol::{Auth, Request, Response, recv, send};

	let home = TempDir::new().unwrap();
	let host = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = host.local_addr().unwrap().to_string();
	let mut command = testd_command(
		home.path(),
		&["run", "--host", &address, "app.example:3000", "--", "sh", "-c", "echo $$; sleep 30"],
	);
	command
		.env("TESTD_TOKEN", "fixture-token")
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	let mut command = tokio::process::Command::from(command);
	let mut child = command.kill_on_drop(true).spawn().unwrap();
	let mut output = BufReader::new(child.stdout.take().unwrap());
	let mut errors = BufReader::new(child.stderr.take().unwrap());
	let mut stderr = String::new();
	let mut line = String::new();
	tokio::time::timeout(Duration::from_secs(5), output.read_line(&mut line))
		.await
		.unwrap()
		.unwrap();
	let group: u32 = line.trim().parse().unwrap();
	let status = std::fs::read_to_string(format!("/proc/{}/status", child.id().unwrap())).unwrap();
	let caught = status
		.lines()
		.find_map(|line| line.strip_prefix("SigCgt:"))
		.and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
		.expect("SIGTERM handler status");
	let handles_termination_before_registration = caught & (1 << 14) != 0;
	let result = tokio::time::timeout(Duration::from_secs(10), async {
		let (stream, _) = host.accept().await.unwrap();
		let mut reader = BufReader::new(stream);
		assert!(recv::<_, Auth>(&mut reader).await.unwrap().is_some());
		send(reader.get_mut(), &Response::Ok).await.unwrap();
		assert!(matches!(recv::<_, Request>(&mut reader).await.unwrap(), Some(Request::Register { .. })));
		send(reader.get_mut(), &Response::Ok).await.unwrap();
		while !stderr.contains("[reg]   app.example") {
			assert_ne!(errors.read_line(&mut stderr).await.unwrap(), 0, "client exited before registration: {stderr}");
		}
		assert!(
			tokio::process::Command::new("kill")
				.args(["-TERM", &child.id().unwrap().to_string()])
				.status()
				.await
				.unwrap()
				.success()
		);
		let deregistered = recv::<_, Request>(&mut reader).await.unwrap();
		let status = child.wait().await.unwrap();
		(deregistered, status)
	})
	.await;
	/* Clean up the fixture group even if the termination contract regresses. */
	let _ = tokio::process::Command::new("kill")
		.args(["-KILL", "--", &format!("-{group}")])
		.stderr(Stdio::null())
		.status()
		.await;
	let (deregistered, status) = result.expect("SIGTERM must finish cleanup instead of abandoning the command");
	tokio::time::timeout(Duration::from_secs(3), errors.read_to_string(&mut stderr))
		.await
		.expect("child stderr remained open")
		.unwrap();
	assert!(handles_termination_before_registration, "SIGTERM handler was not ready before the child started");
	assert!(matches!(deregistered, Some(Request::Deregister { .. })), "{deregistered:?}; {status}; {stderr}");
	assert!(!status.success(), "the interrupted command must not be reported as successful");
}

#[test]
fn cli_does_not_offer_a_hosts_helper_command() {
	let home = TempDir::new().unwrap();
	let help = testd(home.path(), &["--help"]);
	assert!(help.status.success());
	assert!(!String::from_utf8_lossy(&help.stdout).contains("setup-hosts-helper"));
	let removed = testd(home.path(), &["setup-hosts-helper", "--help"]);
	assert!(!removed.status.success(), "the removed command must not be accepted");
}

#[test]
fn uninstall_help_offers_only_purge() {
	let home = TempDir::new().unwrap();
	let out = testd(home.path(), &["uninstall", "--help"]);
	assert!(out.status.success());
	let help = String::from_utf8_lossy(&out.stdout);
	assert!(help.contains("--purge"), "{help}");
	assert!(!help.contains("--keep-resolver"), "{help}");
	assert!(!help.contains("--keep-certificate"), "{help}");
}

#[cfg(windows)]
#[test]
fn windows_uninstall_preserves_local_state_without_an_ownership_id() {
	let home = TempDir::new().unwrap();
	let pki = config_dir(home.path()).join("pki");
	testd_pki::Ca::load_or_init(&pki).unwrap();
	let root = pki.join("root.crt");
	let before = std::fs::read(&root).unwrap();
	for arguments in [&["uninstall"][..], &["uninstall", "--purge"]] {
		let result = testd(home.path(), arguments);
		let stderr = String::from_utf8_lossy(&result.stderr);
		assert!(!result.status.success(), "{stderr}");
		assert!(stderr.contains("private installation ownership ID is missing"), "{stderr}");
		assert_eq!(std::fs::read(&root).unwrap(), before);
	}
}

#[cfg(unix)]
#[test]
fn init_creates_private_directories_under_a_group_writable_umask() {
	use std::os::unix::fs::PermissionsExt;

	let home = TempDir::new().unwrap();
	let original = testd_command(home.path(), &["init", "--caddyfile", ""]);
	let mut command = Command::new("sh");
	command
		.args(["-c", "umask 0002; exec \"$@\"", "sh"])
		.arg(original.get_program())
		.args(original.get_args())
		.current_dir(home.path());
	for (name, value) in original.get_envs() {
		if let Some(value) = value {
			command.env(name, value);
		} else {
			command.env_remove(name);
		}
	}
	let output = command.output().expect("run init with a child-only umask");
	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
	let directory = config_dir(home.path());
	for path in [home.path().join(".config"), directory.clone(), directory.join("pki")] {
		let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
		assert_eq!(mode, 0o700, "{}", path.display());
	}
	for name in ["config.toml", "pki/root.crt", "pki/root.key", "pki/node.crt", "pki/node.key"] {
		let mode = std::fs::metadata(directory.join(name)).unwrap().permissions().mode() & 0o777;
		assert_eq!(mode, 0o600, "{name}");
	}
}

#[test]
fn init_is_idempotent() {
	let home = TempDir::new().unwrap();

	let first = init(home.path());
	assert!(first.status.success(), "first init failed: {}", String::from_utf8_lossy(&first.stderr));
	let config_before = config(home.path());

	let second = init(home.path());
	assert!(second.status.success(), "second init failed: {}", String::from_utf8_lossy(&second.stderr));
	assert_eq!(config_before, config(home.path()), "re-init must keep the host config");
}

#[test]
fn readme_host_configuration_uses_supported_keys() {
	let config: testd_core::config::HostConfig = toml::from_str("").unwrap();
	let value = toml::Value::try_from(config).unwrap();
	let host = value.as_table().unwrap();
	let readme = include_str!("../README.md").replace("\r\n", "\n");
	for readme in [readme.clone(), readme.replace('\n', "\r\n")] {
		let section = readme
			.split_once("Useful `[host]` keys:")
			.expect("host configuration table exists")
			.1
			.split_once("Client state")
			.expect("host configuration table ends before client state")
			.0;
		let mut keys = 0;
		for line in section.lines().filter(|line| line.starts_with("| `")) {
			let key = line.split('`').nth(1).unwrap();
			assert!(host.contains_key(key), "README documents unsupported host setting {key}");
			keys += 1;
		}
		assert!(keys > 0, "host configuration table is empty");
	}
}

#[test]
fn init_defaults_to_loopback_listeners() {
	let home = TempDir::new().unwrap();
	assert!(init(home.path()).status.success());

	let table: toml::Value = toml::from_str(&config(home.path())).unwrap();
	let host: testd_core::config::HostConfig = table["host"].clone().try_into().unwrap();
	assert_eq!(host.listen_addr.to_string(), "127.0.0.1:7737");
	assert_eq!(host.edge_addr.to_string(), "127.0.0.1:443");
	assert_eq!(host.http_addr.to_string(), "127.0.0.1:7740");
	assert_eq!(host.local_dashboard_url(), "http://127.0.0.1:7737");
}

#[test]
fn init_writes_and_keeps_an_operator_secret() {
	let home = TempDir::new().unwrap();
	assert!(init(home.path()).status.success());
	let first = operator_secret(home.path());
	assert!(first.len() >= 16, "secret too short: {first:?}");

	assert!(init(home.path()).status.success());
	assert_eq!(operator_secret(home.path()), first, "re-init must keep the operator secret");
}

#[test]
fn a_user_written_leaf_profile_remains_readable() {
	let home = TempDir::new().unwrap();
	let dir = config_dir(home.path());
	std::fs::create_dir_all(&dir).unwrap();
	std::fs::write(dir.join("leaf.toml"), "[profiles.work]\nhosts = ['192.0.2.1:7737']\n").unwrap();
	let out = testd_command(home.path(), &["run", "--node-profile", "work", "app.example:3000"])
		.env("TESTD_TOKEN", "fixture-token")
		.output()
		.unwrap();
	let error = String::from_utf8_lossy(&out.stderr);
	assert!(!out.status.success());
	assert!(error.contains("host is not paired; run `testd pair"), "{error}");
}

#[test]
fn init_uses_the_fixed_test_tld() {
	let home = TempDir::new().unwrap();
	let out = init(home.path());
	assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

	let config = config(home.path());
	assert!(!config.contains("tld"), "the TLD is not configurable: {config}");
	let stderr = String::from_utf8_lossy(&out.stderr);
	assert!(stderr.contains(".test"), "{stderr}");
}

#[test]
fn init_has_no_tld_option() {
	let home = TempDir::new().unwrap();
	let out = testd(home.path(), &["init", "--caddyfile", "", "--tld", "test"]);
	assert!(!out.status.success(), "--tld must no longer be accepted");
	let stderr = String::from_utf8_lossy(&out.stderr);
	assert!(stderr.contains("unexpected argument"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn init_reports_an_already_configured_resolver() {
	use std::os::unix::fs::PermissionsExt;
	use testd_core::config::DEFAULT_DNS_PORT;

	let home = TempDir::new().unwrap();
	let bin = home.path().join("bin");
	std::fs::create_dir(&bin).unwrap();
	let resolvectl = bin.join("resolvectl");
	std::fs::write(
		&resolvectl,
		format!(
			"#!/bin/sh\ncase \"$1\" in\n  dns) printf 'Global: 127.0.0.1:{DEFAULT_DNS_PORT}\\n' ;;\n\
			  domain) printf 'Global: ~test\\n' ;;\n  *) exit 1 ;;\nesac\n"
		),
	)
	.unwrap();
	std::fs::set_permissions(&resolvectl, std::fs::Permissions::from_mode(0o755)).unwrap();

	let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
	let out = Command::new(env!("CARGO_BIN_EXE_testd"))
		.args(["init", "--caddyfile", ""])
		.env("HOME", home.path())
		.env("PATH", path)
		.env_remove("TESTD_HOST")
		.env_remove("TESTD_TLD")
		.env_remove("TESTD_HOST_TLD")
		.env_remove("TESTD_CADDYFILE")
		.env_remove("TESTD_YES")
		.env_remove("TESTD_TOKEN")
		.env_remove("TESTD_TOKEN_PROFILE")
		.env_remove("TESTD_PROFILE")
		.output()
		.expect("run testd");

	assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
	let stderr = String::from_utf8_lossy(&out.stderr);
	assert!(stderr.contains("already configured"), "{stderr}");
	assert!(!stderr.contains("deferred"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn uninstall_keeps_data_and_legacy_paths_when_root_certificate_is_missing() {
	let home = TempDir::new().unwrap();
	let unrelated = home.path().join("unrelated-file");
	std::fs::write(&unrelated, "keep this file").unwrap();
	let config = config_dir(home.path()).join("config.toml");
	std::fs::create_dir_all(config.parent().unwrap()).unwrap();
	std::fs::write(&config, format!("[host]\nhosts_helper_path = {:?}\n", unrelated.to_str().unwrap())).unwrap();
	let (path, log) = fake_sudo(home.path());
	let out = testd_command(home.path(), &["uninstall", "--purge"])
		.env("PATH", path)
		.env("TESTD_SUDO_LOG", &log)
		.output()
		.unwrap();
	let stderr = String::from_utf8_lossy(&out.stderr);
	assert!(!out.status.success(), "missing certificate must be reported: {stderr}");
	assert!(stderr.contains("missing") && stderr.contains("trust was not removed"), "{stderr}");
	assert!(config.is_file(), "local data must survive incomplete cleanup");
	assert_eq!(std::fs::read_to_string(unrelated).unwrap(), "keep this file");
	let calls = std::fs::read_to_string(log).unwrap_or_default();
	assert!(calls.is_empty(), "unowned state and obsolete helper paths must not be changed: {calls}");
}

#[cfg(target_os = "linux")]
#[test]
fn uninstall_refuses_invalid_config_before_system_cleanup() {
	let home = TempDir::new().unwrap();
	let config = config_dir(home.path()).join("config.toml");
	std::fs::create_dir_all(config.parent().unwrap()).unwrap();
	std::fs::write(&config, "[host]\npki_dir = [\n").unwrap();
	let (path, log) = fake_sudo(home.path());
	let out = testd_command(home.path(), &["uninstall", "--purge"])
		.env("PATH", path)
		.env("TESTD_SUDO_LOG", &log)
		.output()
		.unwrap();
	let stderr = String::from_utf8_lossy(&out.stderr);
	assert!(!out.status.success(), "an invalid config must be reported: {stderr}");
	assert!(stderr.contains("cannot load the host configuration"), "{stderr}");
	assert_eq!(std::fs::read_to_string(config).unwrap(), "[host]\npki_dir = [\n");
	assert!(std::fs::read_to_string(log).unwrap_or_default().is_empty());
}

#[test]
fn share_without_a_daemon_says_the_tunnel_lives_in_one() {
	let home = TempDir::new().unwrap();
	assert!(init(home.path()).status.success());

	for args in [vec!["share", "app.example"], vec!["share", "--list"], vec!["share", "--stop", "app.example"]] {
		let out = testd(home.path(), &args);
		assert!(!out.status.success(), "{args:?} must fail without a daemon");
		let stderr = String::from_utf8_lossy(&out.stderr);
		assert!(stderr.contains("no daemon is running"), "{args:?}: {stderr}");
	}
}

#[test]
fn share_rejects_an_unknown_provider_before_asking_the_daemon() {
	let home = TempDir::new().unwrap();
	assert!(init(home.path()).status.success());

	let out = testd(home.path(), &["share", "app.example", "--provider", "mystery"]);
	assert!(!out.status.success());
	let stderr = String::from_utf8_lossy(&out.stderr);
	assert!(stderr.contains("unknown provider"), "{stderr}");
	assert!(stderr.contains("cloudflared"), "the message lists the providers: {stderr}");
}

#[test]
fn version_matches_the_package() {
	let output = std::process::Command::new(env!("CARGO_BIN_EXE_testd"))
		.arg("--version")
		.output()
		.unwrap();
	assert!(output.status.success());
	assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), concat!("testd ", env!("CARGO_PKG_VERSION")));
}

#[test]
fn access_ids_may_start_with_a_hyphen() {
	let home = TempDir::new().unwrap();
	for id in ["-abc1234", "-hbc1234", "--help12", "-Vbc1234", "--revoke"] {
		for args in [["approve", id].as_slice(), ["deny", id].as_slice(), ["tokens", "--revoke", id].as_slice()] {
			let output = testd(home.path(), args);
			/* Reach the missing-daemon error, not clap's parser/help/version handling. */
			assert_eq!(output.status.code(), Some(1), "{}", String::from_utf8_lossy(&output.stderr));
		}
	}
}

#[test]
fn doctor_missing_config_exits_1_with_json() {
	let home = TempDir::new().unwrap();
	let out = testd(home.path(), &["doctor", "--json"]);
	assert_eq!(out.status.code(), Some(1));
	let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
	assert_eq!(value["exit_code"], 1);
	assert_eq!(value["ok"], false);
	assert_eq!(value["checks"][0]["name"], "config");
}

#[tokio::test]
async fn doctor_without_a_host_starts_and_stops_its_https_probe() {
	use std::net::TcpListener;
	use std::time::Duration;

	let home = TempDir::new().unwrap();
	let listener = TcpListener::bind("127.0.0.1:0").unwrap();
	let edge_addr = listener.local_addr().unwrap();
	drop(listener);
	let directory = config_dir(home.path());
	std::fs::create_dir_all(&directory).unwrap();
	std::fs::write(
		directory.join("config.toml"),
		format!("[host]\nsecret = 'doctor-fixture'\ncaddy_config_path = ''\nedge_addr = '{edge_addr}'\n"),
	)
	.unwrap();
	testd_pki::Ca::load_or_init(&directory.join("pki")).unwrap();

	for _ in 0..2 {
		let mut command = tokio::process::Command::from(testd_command(home.path(), &["doctor", "--json"]));
		let output = tokio::time::timeout(Duration::from_secs(30), command.kill_on_drop(true).output())
			.await
			.expect("doctor must finish without a running host")
			.unwrap();
		let value: serde_json::Value = serde_json::from_slice(&output.stdout)
			.unwrap_or_else(|error| panic!("doctor JSON: {error}; {}", String::from_utf8_lossy(&output.stderr)));
		let edge = value["checks"]
			.as_array()
			.unwrap()
			.iter()
			.find(|check| check["name"] == "edge")
			.unwrap();
		/* The fixture root is not installed, but HTTPS must serve and trust must still be checked. */
		assert!(matches!(edge["detail"].as_str(), Some("ready" | "certificate not trusted")), "{value}");
		assert!(!directory.join("control.json").exists(), "doctor must not leave a daemon running");
		TcpListener::bind(edge_addr).expect("doctor must release the HTTPS port on exit");
	}
}

#[test]
fn run_warns_about_single_label_names_before_connecting() {
	let home = TempDir::new().unwrap();
	#[cfg(unix)]
	let command = ["true"];
	#[cfg(windows)]
	let command = ["cmd", "/C", "exit"];
	let args: Vec<&str> = ["run", "app:3000", "--host", "127.0.0.1:1", "--"]
		.into_iter()
		.chain(command)
		.collect();
	let out = testd(home.path(), &args);
	// The host is unreachable, but the warning comes before the connection phase.
	let stderr = String::from_utf8_lossy(&out.stderr);
	assert!(stderr.contains("single-label") || stderr.contains("<service>.<project>.<tld>"), "{stderr}");
}

#[test]
fn deregister_is_not_a_cli_command() {
	let home = TempDir::new().unwrap();
	let help = testd(home.path(), &["--help"]);
	assert!(help.status.success());
	assert!(
		!String::from_utf8_lossy(&help.stdout)
			.lines()
			.any(|line| line.split_whitespace().next() == Some("deregister"))
	);
	let removed = testd(home.path(), &["deregister", "app"]);
	assert_eq!(removed.status.code(), Some(2));
	assert!(String::from_utf8_lossy(&removed.stderr).contains("unrecognized subcommand"));
}

#[tokio::test]
async fn a_leaf_without_a_credential_requests_one_and_saves_it() {
	use testd_core::protocol::{Auth, Request, Response, recv, send};
	use tokio::io::BufReader;
	use tokio::net::TcpListener;

	let home = TempDir::new().unwrap();
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let host = tokio::spawn(async move {
		let (stream, _) = listener.accept().await.unwrap();
		let (reader, mut writer) = stream.into_split();
		let mut reader = BufReader::new(reader);
		let auth: Auth = recv(&mut reader).await.unwrap().unwrap();
		assert!(auth.token.is_empty());
		let request = auth.request_token.unwrap();
		assert!(!request.label.is_empty());
		assert_eq!(request.names, ["app"]);
		send(&mut writer, &Response::Pending { id: "req-1".into() }).await.unwrap();
		send(&mut writer, &Response::Token { token: "issued-token".into() })
			.await
			.unwrap();
		let request: Request = recv(&mut reader).await.unwrap().unwrap();
		assert!(matches!(request, Request::Register { domain, target, .. } if domain == "app" && target == "3000"));
		send(&mut writer, &Response::Ok).await.unwrap();
		send(&mut writer, &Response::Stopped { domain: "app.test".into() })
			.await
			.unwrap();
	});
	let mut command =
		tokio::process::Command::from(testd_command(home.path(), &["run", "app:3000", "--host", &addr.to_string()]));
	command.kill_on_drop(true);
	let out = tokio::time::timeout(std::time::Duration::from_secs(5), command.output())
		.await
		.expect("leaf did not stop after the host stopped it")
		.unwrap();
	assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
	host.await.expect("fake host completed");
	let credential = config_dir(home.path()).join("credentials/default");
	assert_eq!(std::fs::read_to_string(&credential).unwrap().trim(), "issued-token");
}

#[tokio::test]
async fn run_exits_with_the_host_rejection_instead_of_retrying() {
	use testd_core::protocol::{Auth, Request, Response, recv, send};
	use tokio::io::BufReader;
	use tokio::net::TcpListener;

	let home = TempDir::new().unwrap();
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let host = tokio::spawn(async move {
		let (stream, _) = listener.accept().await.unwrap();
		let (reader, mut writer) = stream.into_split();
		let mut reader = BufReader::new(reader);
		let auth: Auth = recv(&mut reader).await.unwrap().unwrap();
		assert_eq!(auth.token, "test-token");
		send(&mut writer, &Response::Ok).await.unwrap();
		let request: Request = recv(&mut reader).await.unwrap().unwrap();
		assert!(matches!(request, Request::Register { .. }));
		send(&mut writer, &Response::terminal_error("name is already registered"))
			.await
			.unwrap();
	});

	let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_testd"));
	command
		.args(["run", "app:3000", "--host", &addr.to_string()])
		.env("HOME", home.path())
		.env("APPDATA", home.path().join("AppData/Roaming"))
		.env("USERPROFILE", home.path())
		.env("TESTD_TOKEN", "test-token")
		.env_remove("TESTD_HOSTS")
		.env_remove("TESTD_HOST")
		.env_remove("TESTD_TOKEN_PROFILE")
		.env_remove("TESTD_PROFILE")
		.current_dir(home.path())
		.kill_on_drop(true);
	let output = tokio::time::timeout(std::time::Duration::from_secs(5), command.output())
		.await
		.expect("client kept retrying the rejected registration")
		.unwrap();
	host.await.unwrap();
	assert!(!output.status.success());
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(stderr.contains("name is already registered"), "{stderr}");
	assert!(!stderr.contains("retrying"), "{stderr}");
}

#[test]
fn host_config_has_no_leaf_credentials() {
	let home = TempDir::new().unwrap();
	assert!(init(home.path()).status.success());
	let config = config(home.path());
	assert!(!config.contains("[client]"), "{config}");
	assert!(!config.contains("token ="), "{config}");
}
