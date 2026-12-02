use super::*;

struct FailedPipe;

impl tokio::io::AsyncRead for FailedPipe {
	fn poll_read(
		self: std::pin::Pin<&mut Self>,
		_: &mut std::task::Context<'_>,
		_: &mut tokio::io::ReadBuf<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		std::task::Poll::Ready(Err(std::io::Error::other("fixture pipe failure")))
	}
}

#[tokio::test]
async fn pipe_read_errors_keep_partial_output_and_report_the_stream() {
	let reader = std::io::Cursor::new(b"partial diagnostic").chain(FailedPipe);
	let (events, mut received) = mpsc::channel(4);
	let task = spawn_output_reader(reader, OutputStream::Stdout, events);
	tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
	let mut captured = Vec::new();
	while let Some(event) = received.recv().await {
		captured.push(event);
	}
	assert_eq!(output(&captured, OutputStream::Stdout), ["partial diagnostic"]);
	assert_eq!(output(&captured, OutputStream::Stderr), ["testd: could not read command stdout: fixture pipe failure"]);
}

#[tokio::test]
async fn a_stalled_pipe_reports_incomplete_capture_and_releases_its_sender() {
	let (reader, _writer) = tokio::io::duplex(64);
	let (events, mut received) = mpsc::channel(4);
	let task = spawn_output_reader(reader, OutputStream::Stdout, events.clone());
	tokio::time::timeout(Duration::from_secs(5), drain_output_readers(vec![task], &events))
		.await
		.unwrap()
		.unwrap();
	drop(events);
	let Some(LaunchEvent::Output { stream: OutputStream::Stderr, line }) = received.recv().await else {
		panic!("missing capture timeout diagnostic");
	};
	assert!(line.contains("captured output may be incomplete"), "{line}");
	let closed = tokio::time::timeout(Duration::from_secs(1), received.recv()).await;
	assert!(matches!(closed, Ok(None)), "a reader retained the event sender after cleanup");
}

#[cfg(windows)]
#[tokio::test]
async fn powershell_listener_reaches_confirmed_in_the_chosen_project_directory() {
	let host = fake_host().await;
	let directory = tempfile::Builder::new().prefix("testd project ").tempdir().unwrap();
	std::fs::write(directory.path().join("marker file.txt"), "listener-project-marker").unwrap();
	let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let port = reserved.local_addr().unwrap().port();
	drop(reserved);
	let mut spec = LaunchSpec::new("powershell", vec![Entry::new("app", port.to_string())]);
	spec.cwd = Some(directory.path().to_owned());
	spec.args = vec![
		"-NoProfile".into(),
		"-NonInteractive".into(),
		"-Command".into(),
		format!(
			concat!(
				"$listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, {}); ",
				"$listener.Start(); [Console]::Out.WriteLine([IO.File]::ReadAllText('marker file.txt')); ",
				"Start-Sleep -Seconds 30"
			),
			port
		),
	];
	let mut launch = launch(spec, config(&host.addr)).await.unwrap();
	tokio::time::timeout(Duration::from_secs(30), async {
		let mut has_marker = false;
		let mut is_confirmed = false;
		while !has_marker || !is_confirmed {
			match launch.events().recv().await.expect("launch events closed") {
				LaunchEvent::Output { stream: OutputStream::Stdout, line } => {
					has_marker |= line == "listener-project-marker";
				},
				LaunchEvent::State { state: EntryState::Confirmed, .. } => is_confirmed = true,
				event @ (LaunchEvent::Failed { .. } | LaunchEvent::Exited { .. }) => panic!("{event:?}"),
				_ => {},
			}
		}
	})
	.await
	.expect("PowerShell listener did not become ready");
	launch.stop().await.unwrap();
}

async fn completed(spec: LaunchSpec) -> Vec<LaunchEvent> {
	let host = fake_host().await;
	let mut launch = launch(spec, config(&host.addr)).await.unwrap();
	tokio::time::timeout(Duration::from_secs(30), async {
		let mut events = Vec::new();
		loop {
			let event = launch.events().recv().await.expect("launch ended without a terminal event");
			let is_done = matches!(event, LaunchEvent::Exited { .. } | LaunchEvent::Failed { .. });
			events.push(event);
			if is_done {
				return events;
			}
		}
	})
	.await
	.expect("launch did not finish")
}

fn output(events: &[LaunchEvent], expected: OutputStream) -> Vec<&str> {
	events
		.iter()
		.filter_map(|event| match event {
			LaunchEvent::Output { stream, line } if *stream == expected => Some(line.as_str()),
			_ => None,
		})
		.collect()
}

#[tokio::test]
async fn non_utf8_output_and_unterminated_tails_survive_startup_failure() {
	#[cfg(unix)]
	let (program, args) = (
		"sh",
		vec![
			"-c",
			concat!(
				"printf 'utf8-\\317\\200\\nout-\\377\\nstdout-tail'; ",
				"printf 'err-\\377\\r\\nafter-error\\nstderr-tail' >&2; exit 7"
			),
		],
	);
	#[cfg(windows)]
	let (program, args) = (
		"powershell",
		vec![
			"-NoProfile",
			"-NonInteractive",
			"-Command",
			concat!(
				"$o = [Console]::OpenStandardOutput(); $e = [Console]::OpenStandardError(); ",
				"$b = [byte[]](117,116,102,56,45,207,128,10); $o.Write($b,0,$b.Length); ",
				"$b = [byte[]](111,117,116,45,255,10); $o.Write($b,0,$b.Length); ",
				"$b = [Text.Encoding]::UTF8.GetBytes('stdout-tail'); $o.Write($b,0,$b.Length); ",
				"$b = [byte[]](101,114,114,45,255,13,10); $e.Write($b,0,$b.Length); ",
				"$b = [Text.Encoding]::UTF8.GetBytes('after-error' + [char]10 + 'stderr-tail'); ",
				"$e.Write($b,0,$b.Length); exit 7"
			),
		],
	);
	let mut spec = LaunchSpec::new(program, vec![Entry::new("app", "127.0.0.1:1")]);
	spec.args = args.into_iter().map(String::from).collect();
	let events = completed(spec).await;
	assert!(matches!(events.last(), Some(LaunchEvent::Exited { code: Some(7) })), "{events:?}");
	assert_eq!(output(&events, OutputStream::Stdout), ["utf8-π", "out-�", "stdout-tail"]);
	assert_eq!(output(&events, OutputStream::Stderr), ["err-�", "after-error", "stderr-tail"]);
}

#[tokio::test]
async fn spawn_failures_report_directory_and_os_error_without_arguments_or_environment() {
	let directory = tempfile::tempdir().unwrap();
	let program = directory.path().join("missing-program");
	let mut spec = LaunchSpec::new(&program, vec![Entry::new("app", "127.0.0.1:1")]);
	spec.cwd = Some(directory.path().to_owned());
	spec.args = vec!["private-argument-value".into()];
	spec.env = vec![("PRIVATE_VARIABLE".into(), "private-environment-value".into())];
	let events = completed(spec).await;
	let Some(LaunchEvent::Failed { message }) = events.last() else { panic!("{events:?}") };
	assert!(message.contains(&program.display().to_string()), "{message}");
	assert!(message.contains("working directory:"), "{message}");
	assert!(message.contains(&directory.path().display().to_string()), "{message}");
	assert!(message.contains("os error"), "{message}");
	assert!(!message.contains("private-argument-value"), "{message}");
	assert!(!message.contains("PRIVATE_VARIABLE"), "{message}");
	assert!(!message.contains("private-environment-value"), "{message}");
	assert!(!events.iter().any(|event| matches!(event, LaunchEvent::Started { .. })));
}

#[tokio::test]
async fn an_invalid_project_directory_reports_startup_context() {
	let directory = tempfile::tempdir().unwrap();
	let missing = directory.path().join("missing project");
	let mut spec = spec_with_args("127.0.0.1:1");
	spec.cwd = Some(missing.clone());
	let events = completed(spec).await;
	let Some(LaunchEvent::Failed { message }) = events.last() else { panic!("{events:?}") };
	assert!(message.contains(&missing.display().to_string()), "{message}");
	assert!(message.contains("os error"), "{message}");
}

#[cfg(windows)]
#[tokio::test]
async fn powershell_file_startup_failures_keep_diagnostics_with_relative_and_absolute_paths() {
	let directory = tempfile::Builder::new().prefix("testd project ").tempdir().unwrap();
	let script = directory.path().join("serve.ps1");
	std::fs::write(&script, "throw 'testd-startup-fixture'\r\n").unwrap();
	for path in ["serve.ps1".into(), script.to_str().unwrap().to_owned()] {
		let mut spec = LaunchSpec::new("powershell", vec![Entry::new("app", "127.0.0.1:1")]);
		spec.args = vec!["-NoProfile".into(), "-File".into(), path];
		/* Test the machine policy even if a Bypass test runner exported a process policy. */
		spec.env = vec![("PSExecutionPolicyPreference".into(), String::new())];
		spec.cwd = Some(directory.path().to_owned());
		let events = completed(spec).await;
		assert!(matches!(events.last(), Some(LaunchEvent::Exited { code: Some(1) })), "{events:?}");
		let stderr = output(&events, OutputStream::Stderr).join("\n");
		assert!(stderr.contains("UnauthorizedAccess") || stderr.contains("testd-startup-fixture"), "{stderr}");
	}
}

#[tokio::test]
async fn launch_honors_the_project_directory_and_environment_without_a_shell_wrapper() {
	let directory = tempfile::Builder::new().prefix("testd project ").tempdir().unwrap();
	std::fs::write(directory.path().join("marker file.txt"), "project-marker").unwrap();
	const VALUE: &str = "literal 'quoted' \"value\" & $HOME; trailing\\";
	#[cfg(unix)]
	let (program, args) =
		("sh", vec!["-c", "cat 'marker file.txt'; printf '\\n%s\\n' \"$TESTD_LAUNCH_VALUE\"; exit 7"]);
	#[cfg(windows)]
	let (program, args) = (
		"powershell",
		vec![
			"-NoProfile",
			"-NonInteractive",
			"-Command",
			concat!(
				"[Console]::Out.WriteLine([IO.File]::ReadAllText('marker file.txt')); ",
				"[Console]::Out.WriteLine($env:TESTD_LAUNCH_VALUE); exit 7"
			),
		],
	);
	let mut spec = LaunchSpec::new(program, vec![Entry::new("app", "127.0.0.1:1")]);
	spec.args = args.into_iter().map(String::from).collect();
	spec.cwd = Some(directory.path().to_owned());
	spec.env = vec![("TESTD_LAUNCH_VALUE".into(), VALUE.into())];
	let events = completed(spec).await;
	assert!(matches!(events.last(), Some(LaunchEvent::Exited { code: Some(7) })), "{events:?}");
	assert_eq!(output(&events, OutputStream::Stdout), ["project-marker", VALUE]);
}
