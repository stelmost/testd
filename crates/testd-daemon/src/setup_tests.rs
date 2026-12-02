use super::*;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncReadExt;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const CERTIFICATE_PATH: &str = "/api/setup/certificate";

enum Outcome {
	Success,
	Failure,
	Panic,
}

struct FakeOperations {
	installs: AtomicUsize,
	resolver_changes: AtomicUsize,
	is_trusted: AtomicBool,
	has_resolver: AtomicBool,
	entered: tokio::sync::mpsc::UnboundedSender<()>,
	outcomes: Mutex<mpsc::Receiver<Outcome>>,
}

impl SetupOperations for FakeOperations {
	fn status(&self) -> (bool, Option<CertificateStatus>) {
		(self.has_resolver.load(Ordering::SeqCst), Some(certificate_status(self.is_trusted.load(Ordering::SeqCst))))
	}

	fn configure_resolver(&self) -> Result<(), String> {
		self.resolver_changes.fetch_add(1, Ordering::SeqCst);
		self.has_resolver.store(true, Ordering::SeqCst);
		Ok(())
	}

	fn install_certificate(&self) -> Result<CertificateStatus, String> {
		self.installs.fetch_add(1, Ordering::SeqCst);
		self.entered.send(()).unwrap();
		let outcome = self.outcomes.lock().unwrap().recv_timeout(TEST_TIMEOUT).unwrap();
		match outcome {
			Outcome::Success => {
				self.is_trusted.store(true, Ordering::SeqCst);
				Ok(certificate_status(true))
			},
			Outcome::Failure => Err("fixture consent denied".into()),
			Outcome::Panic => panic!("fixture certificate worker panic"),
		}
	}
}

fn certificate_status(trusted: bool) -> CertificateStatus {
	CertificateStatus {
		trusted,
		pki_dir: "fixture/pki".into(),
		root_path: "fixture/pki/root.crt".into(),
		subject: "fixture root".into(),
		issuer: "fixture root".into(),
		fingerprint_sha256: "fixture fingerprint".into(),
		not_after: "fixture expiration".into(),
		summary: "fixture certificate".into(),
		leaf_lifetime_hours: 24,
	}
}

struct Fixture {
	setup: Setup,
	operations: Arc<FakeOperations>,
	entered: tokio::sync::mpsc::UnboundedReceiver<()>,
	outcomes: mpsc::Sender<Outcome>,
}

impl Fixture {
	fn new() -> Self {
		let (entered, started) = tokio::sync::mpsc::unbounded_channel();
		let (outcomes, results) = mpsc::channel();
		let operations = Arc::new(FakeOperations {
			installs: AtomicUsize::new(0),
			resolver_changes: AtomicUsize::new(0),
			is_trusted: AtomicBool::new(false),
			has_resolver: AtomicBool::new(false),
			entered,
			outcomes: Mutex::new(results),
		});
		let setup = start_with_operations(&tokio::runtime::Handle::current(), operations.clone()).unwrap();
		Self { setup, operations, entered: started, outcomes }
	}

	fn post(&self, path: &str) -> String {
		format!(
			"POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\
			X-Testd-Request: 1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
			self.setup.state.token,
		)
	}

	fn install(&self) -> tokio::task::JoinHandle<(u16, Value)> {
		tokio::spawn(http(self.setup.addr, self.post(CERTIFICATE_PATH)))
	}

	async fn started(&mut self) {
		tokio::time::timeout(TEST_TIMEOUT, self.entered.recv()).await.unwrap().unwrap();
	}

	async fn state(&self) -> Value {
		let request = format!(
			"GET /api/setup/state HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
			self.setup.state.token,
		);
		let (status, state) = http(self.setup.addr, request).await;
		assert_eq!(status, 200);
		state
	}
}

async fn response(mut stream: TcpStream) -> (u16, Value) {
	let mut bytes = Vec::new();
	tokio::time::timeout(TEST_TIMEOUT, stream.read_to_end(&mut bytes))
		.await
		.unwrap()
		.unwrap();
	let text = String::from_utf8(bytes).unwrap();
	let (headers, body) = text.split_once("\r\n\r\n").unwrap();
	let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
	(status, serde_json::from_str(body).unwrap())
}

async fn http(addr: SocketAddr, request: String) -> (u16, Value) {
	let mut stream = tokio::time::timeout(TEST_TIMEOUT, TcpStream::connect(addr))
		.await
		.unwrap()
		.unwrap();
	tokio::time::timeout(TEST_TIMEOUT, stream.write_all(request.as_bytes()))
		.await
		.unwrap()
		.unwrap();
	response(stream).await
}

fn assert_conflict(response: (u16, Value), code: &str) {
	assert_eq!(response.0, 409, "{}", response.1);
	assert_eq!(response.1["code"], code);
	assert!(response.1["error"].is_string());
}

async fn wait_for_install(state: &State, is_installing: bool) {
	tokio::time::timeout(TEST_TIMEOUT, async {
		while state.certificate_installing() != is_installing {
			tokio::task::yield_now().await;
		}
	})
	.await
	.unwrap();
}

#[tokio::test]
async fn certificate_install_is_exclusive_across_clients_and_state_remains_readable() {
	let mut fixture = Fixture::new();
	let original = fixture.install();
	fixture.started().await;
	let state = fixture.state().await;
	assert_eq!(state["certificate_installing"], true);
	assert_eq!(state["certificate"]["trusted"], false);
	assert_eq!(state["resolver"], false);

	let mut duplicates = tokio::task::JoinSet::new();
	for _ in 0..8 {
		duplicates.spawn(http(fixture.setup.addr, fixture.post(CERTIFICATE_PATH)));
	}
	for path in ["/api/setup/resolver", "/api/setup/finish"] {
		duplicates.spawn(http(fixture.setup.addr, fixture.post(path)));
	}
	while let Some(result) = duplicates.join_next().await {
		assert_conflict(result.unwrap(), "certificate_install_in_progress");
	}
	assert_eq!(fixture.operations.installs.load(Ordering::SeqCst), 1);
	assert_eq!(fixture.operations.resolver_changes.load(Ordering::SeqCst), 0);

	fixture.outcomes.send(Outcome::Success).unwrap();
	let (status, certificate) = original.await.unwrap();
	assert_eq!(status, 200);
	assert_eq!(certificate["trusted"], true);
	assert_eq!(certificate["root_path"], "fixture/pki/root.crt");
	let state = fixture.state().await;
	assert_eq!(state["certificate_installing"], false);
	assert_eq!(state["certificate"]["trusted"], true);

	let resolver = http(fixture.setup.addr, fixture.post("/api/setup/resolver")).await;
	assert_eq!(resolver.0, 200);
	assert_eq!(resolver.1["ok"], true);
	assert_eq!(fixture.state().await["resolver"], true);
	assert_eq!(fixture.operations.resolver_changes.load(Ordering::SeqCst), 1);
	fixture.setup.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_duplicate_cannot_delay_its_body_until_the_original_install_finishes() {
	let mut fixture = Fixture::new();
	let original = fixture.install();
	fixture.started().await;

	let mut duplicate = TcpStream::connect(fixture.setup.addr).await.unwrap();
	let request = fixture.post(CERTIFICATE_PATH);
	duplicate.write_all(&request.as_bytes()[..request.len() - 2]).await.unwrap();
	/* Admission rejects the duplicate without waiting for its withheld body. */
	assert_conflict(response(duplicate).await, "certificate_install_in_progress");
	fixture.outcomes.send(Outcome::Success).unwrap();
	assert_eq!(original.await.unwrap().0, 200);
	assert_eq!(fixture.operations.installs.load(Ordering::SeqCst), 1);
	fixture.setup.shutdown().await.unwrap();
}

#[tokio::test]
async fn certificate_failures_and_worker_panics_allow_explicit_retry() {
	let mut fixture = Fixture::new();
	for outcome in [Outcome::Failure, Outcome::Panic] {
		let failed = fixture.install();
		fixture.started().await;
		fixture.outcomes.send(outcome).unwrap();
		let (status, error) = failed.await.unwrap();
		assert_eq!(status, 500);
		assert_eq!(error["code"], "certificate_install_failed");
		assert!(error["error"].is_string());
		assert_eq!(fixture.state().await["certificate_installing"], false);

		let retry = fixture.install();
		fixture.started().await;
		fixture.outcomes.send(Outcome::Success).unwrap();
		assert_eq!(retry.await.unwrap().0, 200);
	}
	assert_eq!(fixture.operations.installs.load(Ordering::SeqCst), 4);
	fixture.setup.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_a_certificate_handler_does_not_release_its_running_operation() {
	let mut fixture = Fixture::new();
	let change = fixture.setup.state.begin_change(SetupAction::Certificate).unwrap();
	let handler = tokio::spawn(async move { handle_certificate(&mut Vec::new(), change).await });
	fixture.started().await;
	handler.abort();
	assert!(handler.await.unwrap_err().is_cancelled());
	assert_conflict(http(fixture.setup.addr, fixture.post(CERTIFICATE_PATH)).await, "certificate_install_in_progress");
	assert_eq!(fixture.state().await["certificate_installing"], true);
	fixture.outcomes.send(Outcome::Success).unwrap();
	wait_for_install(&fixture.setup.state, false).await;

	let retry = fixture.install();
	fixture.started().await;
	fixture.outcomes.send(Outcome::Success).unwrap();
	assert_eq!(retry.await.unwrap().0, 200);
	assert_eq!(fixture.operations.installs.load(Ordering::SeqCst), 2);
	fixture.setup.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_waits_for_an_install_whose_handler_was_cancelled() {
	let mut fixture = Fixture::new();
	let change = fixture.setup.state.begin_change(SetupAction::Certificate).unwrap();
	let handler = tokio::spawn(async move { handle_certificate(&mut Vec::new(), change).await });
	fixture.started().await;
	handler.abort();
	assert!(handler.await.unwrap_err().is_cancelled());

	let state = Arc::clone(&fixture.setup.state);
	let mut stop = state.stop.subscribe();
	let shutdown = tokio::spawn(async move { fixture.setup.shutdown().await });
	tokio::time::timeout(TEST_TIMEOUT, stop.changed()).await.unwrap().unwrap();
	assert!(!shutdown.is_finished());
	fixture.outcomes.send(Outcome::Success).unwrap();
	tokio::time::timeout(TEST_TIMEOUT, shutdown).await.unwrap().unwrap().unwrap();
	assert!(!state.certificate_installing());
	assert_eq!(fixture.operations.installs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shutdown_drains_the_install_after_its_client_disconnects() {
	let mut fixture = Fixture::new();
	let mut client = TcpStream::connect(fixture.setup.addr).await.unwrap();
	client.write_all(fixture.post(CERTIFICATE_PATH).as_bytes()).await.unwrap();
	fixture.started().await;
	drop(client);

	let address = fixture.setup.addr;
	let state = Arc::clone(&fixture.setup.state);
	let mut stop = state.stop.subscribe();
	let shutdown = tokio::spawn(async move { fixture.setup.shutdown().await });
	tokio::time::timeout(TEST_TIMEOUT, stop.changed()).await.unwrap().unwrap();
	assert!(!shutdown.is_finished());
	let conflict = state.begin_change(SetupAction::Certificate).err().unwrap();
	assert_eq!(conflict.code, "setup_stopping");
	fixture.outcomes.send(Outcome::Success).unwrap();
	tokio::time::timeout(TEST_TIMEOUT, shutdown).await.unwrap().unwrap().unwrap();
	assert_eq!(fixture.operations.installs.load(Ordering::SeqCst), 1);
	assert!(TcpListener::bind(address).await.is_ok());
}

#[test]
fn shutdown_skips_a_certificate_operation_queued_on_the_blocking_pool() {
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(1)
		.max_blocking_threads(1)
		.enable_all()
		.build()
		.unwrap();
	runtime.block_on(async {
		let mut fixture = Fixture::new();
		let (release, blocked) = mpsc::channel();
		let (entered, ready) = tokio::sync::oneshot::channel();
		let blocker = tokio::task::spawn_blocking(move || {
			entered.send(()).unwrap();
			blocked.recv_timeout(TEST_TIMEOUT).unwrap();
		});
		tokio::time::timeout(TEST_TIMEOUT, ready).await.unwrap().unwrap();
		let install = fixture.install();
		wait_for_install(&fixture.setup.state, true).await;
		let mut stop = fixture.setup.state.stop.subscribe();
		let shutdown = tokio::spawn(async move { fixture.setup.shutdown().await });
		tokio::time::timeout(TEST_TIMEOUT, stop.changed()).await.unwrap().unwrap();
		assert!(!shutdown.is_finished());
		release.send(()).unwrap();
		blocker.await.unwrap();
		let (status, error) = install.await.unwrap();
		assert_eq!(status, 500);
		assert_eq!(error["code"], "certificate_install_failed");
		assert_eq!(error["error"], "the setup server is stopping");
		tokio::time::timeout(TEST_TIMEOUT, shutdown).await.unwrap().unwrap().unwrap();
		assert_eq!(fixture.operations.installs.load(Ordering::SeqCst), 0);
		assert!(fixture.entered.try_recv().is_err());
	});
}

#[test]
fn dropping_setup_skips_a_certificate_operation_queued_on_the_blocking_pool() {
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(1)
		.max_blocking_threads(1)
		.enable_all()
		.build()
		.unwrap();
	runtime.block_on(async {
		let fixture = Fixture::new();
		let (release, blocked) = mpsc::channel();
		let (entered, ready) = tokio::sync::oneshot::channel();
		let blocker = tokio::task::spawn_blocking(move || {
			entered.send(()).unwrap();
			blocked.recv_timeout(TEST_TIMEOUT).unwrap();
		});
		tokio::time::timeout(TEST_TIMEOUT, ready).await.unwrap().unwrap();
		let change = fixture.setup.state.begin_change(SetupAction::Certificate).unwrap();
		let operations = fixture.operations.clone();
		let operation = change.run(move || operations.install_certificate());
		tokio::pin!(operation);
		/* Poll once to enqueue the operation behind the occupied blocking thread. */
		assert!(futures_util::poll!(operation.as_mut()).is_pending());
		drop(fixture.setup);
		release.send(()).unwrap();
		blocker.await.unwrap();
		let (_change, result) = tokio::time::timeout(TEST_TIMEOUT, operation).await.unwrap().unwrap();
		assert_eq!(result.unwrap_err(), "the setup server is stopping");
		assert_eq!(fixture.operations.installs.load(Ordering::SeqCst), 0);
	});
}

#[tokio::test]
async fn completed_setup_rejects_stale_clients_before_any_native_operation() {
	let mut fixture = Fixture::new();
	let mut finish = fixture.setup.state.begin_change(SetupAction::Change).unwrap();
	finish.complete();
	drop(finish);
	for path in [CERTIFICATE_PATH, "/api/setup/resolver", "/api/setup/finish"] {
		assert_conflict(http(fixture.setup.addr, fixture.post(path)).await, "setup_complete");
	}
	assert_eq!(fixture.operations.installs.load(Ordering::SeqCst), 0);
	assert_eq!(fixture.operations.resolver_changes.load(Ordering::SeqCst), 0);
	fixture.setup.shutdown().await.unwrap();
}
