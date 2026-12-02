//! Saved local commands and SSH apps with names owned for the launch's lifetime.
//!
//! This is a local-only feature. The dashboard serves it from the loopback
//! listener; the authenticated listener never exposes process control.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::{Ipv4Addr, TcpListener};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

use testd_client::Entry;
use testd_client::ssh::{self, RemoteCommand};
use testd_client::supervisor::{self, EntryState, LaunchEvent, LaunchSpec, OutputStream, Readiness};
use testd_core::config::{config_dir, host_tld, write_private};
use testd_core::validate::{normalize_bare_domain, validate_domain};

use crate::ssh_prompt::{Askpass, Prompt, Prompts};

const FILE: &str = "launches.json";
const MAX_LOG_LINES: usize = 500;

/// One name:target pair in a saved launch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchEntryDef {
	pub domain: String,
	/// Empty, `auto`, a port, or an explicit `host:port`.
	#[serde(default)]
	pub target: String,
}

/// A saved quick launch. Running state is deliberately separate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchDefinition {
	#[serde(default)]
	pub id: String,
	pub label: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ssh: Option<SshForward>,
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub program: String,
	#[serde(default)]
	pub args: Vec<String>,
	#[serde(default)]
	pub cwd: Option<String>,
	#[serde(default)]
	pub env: Vec<(String, String)>,
	pub entries: Vec<LaunchEntryDef>,
	#[serde(default)]
	pub share: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshForward {
	pub host: String,
	pub port: NonZeroU16,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub command: Option<RemoteCommand>,
}

impl SshForward {
	fn validate(&self) -> Result<(), String> {
		let host = self.host.as_str();
		if host.is_empty()
			|| host.len() > 255
			|| host.starts_with('-')
			|| host.ends_with('@')
			|| host.starts_with('@')
			|| host.matches('@').count() > 1
			|| !host
				.bytes()
				.all(|byte| byte.is_ascii_alphanumeric() || b"-_.:@[]%".contains(&byte))
		{
			return Err("enter an SSH host alias, address, or user@host".into());
		}
		if let Some(app) = self.app() {
			app.validate().map_err(|error| error.to_string())?;
		}
		Ok(())
	}

	fn app(&self) -> Option<ssh::App> {
		self.command.clone().map(|command| ssh::App { port: self.port, command })
	}

	fn spec(&self, domain: &str, askpass: &Askpass) -> Result<LaunchSpec, String> {
		self.validate()?;
		let reservation = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|error| error.to_string())?;
		let address = reservation.local_addr().map_err(|error| error.to_string())?;
		let mut spec = LaunchSpec::new("ssh", vec![Entry::new(domain.to_owned(), address.to_string())]);
		let forward = format!("{address}:127.0.0.1:{}", self.port);
		let app = self.app();
		spec.args = [
			if app.is_some() { "-T" } else { "-NT" },
			"-Snone",
			"-oForkAfterAuthentication=no",
			"-oBatchMode=no",
			"-oExitOnForwardFailure=yes",
			"-oRemoteCommand=none",
			"-oPermitLocalCommand=no",
			"-oForwardAgent=no",
			"-oForwardX11=no",
			"-oServerAliveInterval=15",
		]
		.into_iter()
		.map(str::to_owned)
		.collect();
		if app.is_some() {
			spec.args.extend(["-oSessionType=default".into(), "-oStdinNull=no".into()]);
		}
		spec.args.extend(["-L".into(), forward, "--".into(), self.host.clone()]);
		if let Some(app) = app {
			spec.args.push(ssh::bootstrap_command());
			spec.readiness = Readiness::ManagedSsh { app, installation: askpass.installation.clone() };
		} else {
			spec.readiness = Readiness::SshHttp;
		}
		spec.env = askpass.env.clone();
		/* Allow SSH authentication, installation approval, and the two release downloads. */
		spec.probe_timeout = Duration::from_secs(if self.command.is_some() { 480 } else { 120 });
		Ok(spec)
	}
}

#[derive(Debug, Clone, Serialize)]
pub struct LaunchView {
	#[serde(flatten)]
	pub definition: LaunchDefinition,
	pub running: bool,
	pub states: Vec<EntryStateView>,
	pub logs: Vec<LogLine>,
	pub error: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ssh_prompt: Option<Prompt>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EntryStateView {
	pub domain: String,
	pub target: String,
	pub state: EntryState,
	pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
	pub stream: OutputStream,
	pub line: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RunPhase {
	Starting,
	Running,
	Stopping,
	#[default]
	Finished,
}

impl RunPhase {
	fn is_active(self) -> bool {
		self != Self::Finished
	}
}

#[derive(Default)]
struct RunState {
	phase: RunPhase,
	states: Vec<EntryStateView>,
	logs: VecDeque<LogLine>,
	error: Option<String>,
}

struct RebindRequest {
	domain: String,
	target: String,
	respond: oneshot::Sender<Result<(), String>>,
}

struct Running {
	stop: mpsc::Sender<()>,
	rebind: mpsc::Sender<RebindRequest>,
	state: Arc<Mutex<RunState>>,
	prompts: Option<Arc<Prompts>>,
	done: watch::Receiver<bool>,
}

/// Definitions plus the currently running supervisors.
pub struct LaunchBook {
	definitions: Mutex<Vec<LaunchDefinition>>,
	running: Mutex<HashMap<String, Running>>,
	path: PathBuf,
	/// Any change to definitions or live state, for live frontends.
	revision: watch::Sender<u64>,
}

impl LaunchBook {
	pub fn load() -> std::io::Result<Self> {
		Self::load_from(path())
	}

	pub(crate) fn load_from(path: PathBuf) -> std::io::Result<Self> {
		let definitions = match testd_core::private_file::read(&path) {
			Ok(data) => serde_json::from_slice::<Vec<LaunchDefinition>>(&data).map_err(|error| {
				std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: {error}", path.display()))
			})?,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
			Err(error) => return Err(error),
		};
		Ok(Self {
			definitions: Mutex::new(definitions),
			running: Mutex::new(HashMap::new()),
			path,
			revision: watch::channel(0).0,
		})
	}

	/// Any change to launch definitions or live state, for live frontends.
	pub fn state_changes(&self) -> watch::Receiver<u64> {
		self.revision.subscribe()
	}

	fn bump(&self) {
		self.revision.send_modify(|revision| *revision = revision.wrapping_add(1));
	}

	fn save(&self, definitions: &[LaunchDefinition]) -> Result<(), String> {
		let data = serde_json::to_vec_pretty(definitions).map_err(|e| e.to_string())?;
		let path = &self.path;
		if let Some(parent) = path.parent() {
			std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
		}
		write_private(path, &data).map_err(|e| e.to_string())
	}

	pub fn upsert(&self, mut definition: LaunchDefinition) -> Result<LaunchDefinition, String> {
		if definition.label.trim().is_empty() {
			return Err("a launch needs a label".into());
		}
		if let Some(ssh) = &definition.ssh {
			ssh.validate()?;
			validate_ssh_launch(&mut definition)?;
		} else if definition.program.trim().is_empty() {
			return Err("a launch needs a program".into());
		}
		if definition.entries.is_empty() {
			return Err("a launch needs at least one name".into());
		}
		let mut domains = std::collections::HashSet::new();
		for entry in &definition.entries {
			if entry.domain.trim().is_empty() {
				return Err("every entry needs a name".into());
			}
			if !domains.insert(entry.domain.clone()) {
				return Err(format!("duplicate name: {}", entry.domain));
			}
		}
		if definition.id.is_empty() {
			definition.id = new_id();
		}

		let mut definitions = self.definitions.lock().expect("launch definitions poisoned");
		let mut replacement = definitions.clone();
		match replacement.iter_mut().find(|saved| saved.id == definition.id) {
			Some(saved) => *saved = definition.clone(),
			None => replacement.push(definition.clone()),
		}
		self.save(&replacement)?;
		*definitions = replacement;
		drop(definitions);
		self.bump();
		Ok(definition)
	}

	pub fn delete(&self, id: &str) -> Result<(), String> {
		let mut running = self.running.lock().expect("launch state poisoned");
		if running
			.get(id)
			.is_some_and(|run| run.state.lock().expect("launch state poisoned").phase.is_active())
		{
			return Err("stop the launch before deleting it".into());
		}
		let mut definitions = self.definitions.lock().expect("launch definitions poisoned");
		let replacement: Vec<_> = definitions.iter().filter(|saved| saved.id != id).cloned().collect();
		self.save(&replacement)?;
		*definitions = replacement;
		running.remove(id);
		drop(definitions);
		drop(running);
		self.bump();
		Ok(())
	}

	/// Every definition with its live state, output, and last error.
	pub fn list(&self) -> Vec<LaunchView> {
		let definitions = self.definitions.lock().expect("launch definitions poisoned").clone();
		let running = self.running.lock().expect("launch state poisoned");
		definitions
			.into_iter()
			.map(|definition| {
				let live = running.get(&definition.id).map(|state| {
					let state = state.state.lock().expect("launch state poisoned");
					(
						state.phase.is_active(),
						state.states.clone(),
						state.logs.iter().cloned().collect(),
						state.error.clone(),
					)
				});
				let (is_running, states, logs, error) = live.unwrap_or_default();
				let ssh_prompt = running.get(&definition.id).and_then(|run| run.prompts.as_ref()?.view());
				LaunchView { definition, running: is_running, states, logs, error, ssh_prompt, url: None }
			})
			.collect()
	}

	/// Start a saved launch. The supervisor connects before spawning the child;
	/// that work happens off the request so the dashboard stays responsive.
	pub fn start(self: &Arc<Self>, id: &str) -> Result<(), String> {
		/* Hold the reservation lock through insertion so concurrent starts cannot spawn two supervisors. */
		let mut running = self.running.lock().expect("launch state poisoned");
		if running
			.get(id)
			.is_some_and(|run| run.state.lock().expect("launch state poisoned").phase.is_active())
		{
			return Err("launch is already running".into());
		}

		let definition = self
			.definitions
			.lock()
			.expect("launch definitions poisoned")
			.iter()
			.find(|saved| saved.id == id)
			.cloned()
			.ok_or_else(|| format!("no launch with id {id}"))?;

		let config = crate::control::client_config()?;
		let (spec, askpass) = self.launch_spec(definition)?;
		let prompts = askpass.as_ref().map(|askpass| Arc::clone(&askpass.prompts));

		let (stop, stop_rx) = mpsc::channel(1);
		let (rebind, rebind_rx) = mpsc::channel(4);
		let state = Arc::new(Mutex::new(RunState { phase: RunPhase::Starting, ..RunState::default() }));
		let (done_tx, done) = watch::channel(false);
		running.insert(id.to_owned(), Running { stop, rebind, state: Arc::clone(&state), prompts, done });
		drop(running);
		self.bump();

		let book = Arc::clone(self);
		tokio::spawn(async move {
			run_launch(book, spec, config, stop_rx, rebind_rx, state).await;
			drop(askpass);
			let _ = done_tx.send(true);
		});
		Ok(())
	}

	fn launch_spec(&self, mut definition: LaunchDefinition) -> Result<(LaunchSpec, Option<Askpass>), String> {
		if definition.ssh.is_some() {
			validate_ssh_launch(&mut definition)?;
			let ssh = definition.ssh.expect("validated SSH launch");
			let askpass = Askpass::start(self.revision.clone(), &ssh.host).map_err(|error| error.to_string())?;
			let spec = ssh.spec(&definition.entries[0].domain, &askpass)?;
			return Ok((spec, Some(askpass)));
		}
		let entries = definition
			.entries
			.into_iter()
			.map(|entry| Entry::new(entry.domain, entry.target))
			.collect();
		let mut spec = LaunchSpec::new(definition.program, entries);
		spec.args = definition.args;
		spec.cwd = definition.cwd.filter(|cwd| !cwd.is_empty()).map(PathBuf::from);
		spec.env = definition.env;
		spec.share = definition.share;
		Ok((spec, None))
	}

	pub fn answer_ssh(&self, id: &str, prompt: &str, answer: Option<String>) -> Result<(), String> {
		let running = self.running.lock().expect("launch state poisoned");
		let run = running
			.get(id)
			.ok_or_else(|| "this SSH launch is no longer waiting".to_owned())?;
		let prompts = run.prompts.as_ref().ok_or_else(|| "this is not an SSH launch".to_owned())?;
		if answer.is_some() {
			return prompts.answer(prompt, answer);
		}
		prompts.answer(prompt, None)?;
		self.stop_run(run)
	}

	fn stop_run(&self, run: &Running) -> Result<(), String> {
		let mut state = run.state.lock().expect("launch state poisoned");
		match state.phase {
			RunPhase::Starting | RunPhase::Running => {
				run.stop.try_send(()).map_err(|_| "launch is already stopping".to_owned())?;
				state.phase = RunPhase::Stopping;
			},
			RunPhase::Stopping | RunPhase::Finished => return Err("launch is already stopping".into()),
		}
		drop(state);
		self.bump();
		Ok(())
	}

	pub fn stop(&self, id: &str) -> Result<(), String> {
		let running = self.running.lock().expect("launch state poisoned");
		let Some(run) = running.get(id) else { return Ok(()) };
		self.stop_run(run)
	}

	pub async fn rebind(&self, id: &str, domain: String, target: String) -> Result<(), String> {
		let (respond, response) = oneshot::channel();
		let sender = {
			let running = self.running.lock().expect("launch state poisoned");
			match running.get(id) {
				Some(run) if run.prompts.is_some() => return Err("SSH forwards use their own loopback port".into()),
				Some(run) => match run.state.lock().expect("launch state poisoned").phase {
					RunPhase::Starting => return Err("launch is still starting".into()),
					RunPhase::Running => Some(run.rebind.clone()),
					RunPhase::Stopping | RunPhase::Finished => return Err("launch stopped".into()),
				},
				None => None,
			}
		};
		let Some(sender) = sender else { return Err("launch is not running".into()) };
		sender
			.send(RebindRequest { domain, target, respond })
			.await
			.map_err(|_| "launch stopped".to_owned())?;
		response.await.map_err(|_| "launch stopped".to_owned())?
	}

	/// Stop every running launch. Called when the daemon shuts down.
	pub async fn shutdown(&self) {
		let running: Vec<(mpsc::Sender<()>, watch::Receiver<bool>)> = self
			.running
			.lock()
			.expect("launch state poisoned")
			.values()
			.map(|state| (state.stop.clone(), state.done.clone()))
			.collect();
		for (stop, done) in &running {
			if !*done.borrow() {
				let _ = stop.send(()).await;
			}
		}
		let cleanup = async {
			for (_, mut done) in running {
				if !*done.borrow() {
					let _ = done.changed().await;
				}
			}
		};
		let _ = tokio::time::timeout(ssh::STOP_TIMEOUT + Duration::from_secs(20), cleanup).await;
	}
}

fn validate_ssh_launch(definition: &mut LaunchDefinition) -> Result<(), String> {
	let [entry] = definition.entries.as_mut_slice() else {
		return Err("an SSH launch needs one name".into());
	};
	if !definition.program.is_empty()
		|| !definition.args.is_empty()
		|| definition.cwd.is_some()
		|| !definition.env.is_empty()
		|| definition.share
		|| !entry.target.is_empty()
	{
		return Err("an SSH launch takes an SSH host, remote port, and local name".into());
	}
	let tld = host_tld();
	entry.domain = normalize_bare_domain(&entry.domain, tld);
	validate_domain(&entry.domain, tld)?;
	if entry.domain == "testd" {
		return Err(format!("testd.{tld} is reserved for the dashboard"));
	}
	Ok(())
}

fn path() -> PathBuf {
	config_dir().join(FILE)
}

fn new_id() -> String {
	static NEXT: AtomicU64 = AtomicU64::new(1);
	let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
	format!("{now:x}-{:x}", NEXT.fetch_add(1, Ordering::SeqCst))
}

async fn run_launch(
	book: Arc<LaunchBook>,
	spec: LaunchSpec,
	config: testd_core::config::ClientConfig,
	mut stop: mpsc::Receiver<()>,
	mut rebind: mpsc::Receiver<RebindRequest>,
	state: Arc<Mutex<RunState>>,
) {
	let mut launch = match supervisor::launch(spec, config).await {
		Ok(launch) => launch,
		Err(e) => {
			let mut state = state.lock().expect("launch state poisoned");
			state.phase = RunPhase::Finished;
			state.error = Some(format!("{e:#}"));
			drop(state);
			book.bump();
			return;
		},
	};
	let Some(mut events) = launch.take_events() else {
		state.lock().expect("launch state poisoned").phase = RunPhase::Finished;
		book.bump();
		return;
	};

	let mut rebinding: Option<Pin<Box<dyn Future<Output = ()> + Send>>> = None;
	let mut output_changed = false;
	let mut output_updates = tokio::time::interval(Duration::from_millis(100));
	output_updates.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	loop {
		tokio::select! {
			/* Batch output notifications so a noisy child cannot refresh the dashboard for every line. */
			_ = output_updates.tick(), if output_changed => {
				output_changed = false;
				book.bump();
			},
			_ = async {
				match rebinding.as_mut() {
					Some(request) => request.await,
					None => std::future::pending().await,
				}
			} => rebinding = None,
			event = events.recv() => {
				let Some(event) = event else { break };
				record(&state, &event);
				if matches!(&event, LaunchEvent::Output { .. }) {
					output_changed = true;
				} else {
					output_changed = false;
					book.bump();
				}
				let done = matches!(&event, LaunchEvent::Exited { .. } | LaunchEvent::Failed { .. });
				if done {
					break;
				}
			},
			Some(()) = stop.recv() => {
				drop(rebinding.take());
				state.lock().expect("launch state poisoned").phase = RunPhase::Stopping;
				let stopping = launch.stop();
				tokio::pin!(stopping);
				loop {
					tokio::select! {
						biased;
						_ = &mut stopping => break,
						Some(event) = events.recv() => record(&state, &event),
					}
				}
				while let Ok(event) = events.try_recv() {
					record(&state, &event);
				}
				book.bump();
				break;
			},
			Some(request) = rebind.recv() => {
				if rebinding.is_some() {
					let _ = request.respond.send(Err("launch is already rebinding".into()));
				} else {
					let launch = &launch;
					rebinding = Some(Box::pin(async move {
						let result = launch.rebind(&request.domain, &request.target).await;
						let _ = request.respond.send(result);
					}));
				}
			},
		}
	}
	book.finish(&state);
}

impl LaunchBook {
	fn finish(&self, state: &Mutex<RunState>) {
		/* Finish this run, not a replacement that may now have the same definition ID. */
		state.lock().expect("launch state poisoned").phase = RunPhase::Finished;
		self.bump();
	}
}

fn record(state: &Arc<Mutex<RunState>>, event: &LaunchEvent) {
	let mut state = state.lock().expect("launch state poisoned");
	match event {
		LaunchEvent::State { domain, target, state: entry, error } => {
			if let Some(existing) = state.states.iter_mut().find(|item| item.domain == *domain) {
				existing.target = target.clone();
				existing.state = *entry;
				if error.is_some() || *entry != EntryState::Configured {
					existing.error = error.clone();
				}
			} else {
				state.states.push(EntryStateView {
					domain: domain.clone(),
					target: target.clone(),
					state: *entry,
					error: error.clone(),
				});
			}
		},
		LaunchEvent::Output { stream, line } => {
			if state.logs.len() == MAX_LOG_LINES {
				state.logs.pop_front();
			}
			state.logs.push_back(LogLine { stream: *stream, line: line.clone() });
		},
		LaunchEvent::Failed { message } => {
			state.phase = RunPhase::Finished;
			state.error = Some(message.clone());
		},
		LaunchEvent::Exited { code } => {
			state.phase = RunPhase::Finished;
			if state.error.is_none() {
				state.error = match code {
					Some(code) if *code != 0 => Some(format!("command exited with status {code}")),
					_ => state.states.iter().find_map(|entry| entry.error.clone()),
				};
			}
		},
		LaunchEvent::Started { .. } => {
			if state.phase == RunPhase::Starting {
				state.phase = RunPhase::Running;
			}
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn definition(id: &str) -> LaunchDefinition {
		LaunchDefinition {
			id: id.into(),
			label: "app".into(),
			ssh: None,
			program: "/bin/true".into(),
			args: Vec::new(),
			cwd: None,
			env: Vec::new(),
			entries: vec![LaunchEntryDef { domain: "app.example".into(), target: "3000".into() }],
			share: false,
		}
	}

	fn book(path: PathBuf) -> LaunchBook {
		LaunchBook {
			definitions: Mutex::new(Vec::new()),
			running: Mutex::new(HashMap::new()),
			path,
			revision: watch::channel(0).0,
		}
	}

	#[test]
	fn definitions_round_trip_and_reject_duplicates() {
		let dir = tempfile::tempdir().unwrap();
		let book = book(dir.path().join("launches.json"));
		let saved = book.upsert(definition("one")).unwrap();
		assert_eq!(saved.id, "one");
		assert_eq!(book.list().len(), 1);

		let mut duplicate = definition("one");
		duplicate.entries.push(duplicate.entries[0].clone());
		assert!(book.upsert(duplicate).is_err());
	}

	#[test]
	fn failed_saves_and_deletes_keep_live_definitions() {
		let dir = tempfile::tempdir().unwrap();
		let book = book(dir.path().join("missing").join("launches.json"));
		book.definitions.lock().unwrap().push(definition("one"));
		std::fs::write(dir.path().join("missing"), b"not a directory").unwrap();
		let mut replacement = definition("one");
		replacement.label = "unsaved".into();
		assert!(book.upsert(replacement).is_err());
		assert_eq!(book.list()[0].definition.label, "app");
		assert!(book.delete("one").is_err());
		assert_eq!(book.list().len(), 1);
	}

	#[test]
	fn corrupt_launch_files_are_not_replaced_with_empty_books() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("launches.json");
		std::fs::write(&path, b"invalid JSON").unwrap();
		assert!(LaunchBook::load_from(path.clone()).is_err());
		assert_eq!(std::fs::read(path).unwrap(), b"invalid JSON");
	}

	#[test]
	fn concurrent_saves_keep_every_definition() {
		let dir = tempfile::tempdir().unwrap();
		let book = Arc::new(book(dir.path().join("launches.json")));
		std::thread::scope(|scope| {
			for index in 0..16 {
				let book = Arc::clone(&book);
				scope.spawn(move || book.upsert(definition(&index.to_string())).unwrap());
			}
		});
		assert_eq!(book.list().len(), 16);
		assert_eq!(LaunchBook::load_from(book.path.clone()).unwrap().list().len(), 16);
	}

	fn reserve_run(book: &LaunchBook, phase: RunPhase) -> (Arc<Mutex<RunState>>, mpsc::Receiver<()>) {
		let state = Arc::new(Mutex::new(RunState { phase, ..RunState::default() }));
		let (stop, receiver) = mpsc::channel(1);
		let (rebind, _) = mpsc::channel(4);
		let (_, done) = watch::channel(false);
		book.running
			.lock()
			.unwrap()
			.insert("one".into(), Running { stop, rebind, state: Arc::clone(&state), prompts: None, done });
		(state, receiver)
	}

	async fn output_test_host() -> (testd_core::config::ClientConfig, tokio::task::JoinHandle<()>) {
		use testd_core::protocol::{self, Auth, Request, Response};
		let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let config = testd_core::config::ClientConfig {
			token: String::new(),
			token_profile: "default".into(),
			hosts: vec![listener.local_addr().unwrap().to_string()],
			node_profile: "default".into(),
		};
		let task = tokio::spawn(async move {
			let (stream, _) = listener.accept().await.unwrap();
			let (reader, mut writer) = stream.into_split();
			let mut reader = tokio::io::BufReader::new(reader);
			protocol::recv::<_, Auth>(&mut reader).await.unwrap().unwrap();
			protocol::send(&mut writer, &Response::Ok).await.unwrap();
			while protocol::recv::<_, Request>(&mut reader).await.unwrap().is_some() {
				protocol::send(&mut writer, &Response::Ok).await.unwrap();
			}
		});
		(config, task)
	}

	#[tokio::test]
	async fn command_output_updates_live_views_and_remains_after_stop() {
		let dir = tempfile::tempdir().unwrap();
		let book = Arc::new(book(dir.path().join("launches.json")));
		book.upsert(definition("one")).unwrap();
		let (state, stop) = reserve_run(&book, RunPhase::Starting);
		let (_rebind, rebind) = mpsc::channel(1);
		let target = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let gate = dir.path().join("start-output");
		#[cfg(unix)]
		let (program, args) = (
			"sh",
			vec![
				"-c",
				concat!(
					"while [ ! -e \"$TESTD_OUTPUT_GATE\" ]; do sleep 0.05; done; ",
					"printf 'ready\\n'; printf 'problem\\n' >&2; sleep 30"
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
					"while (!(Test-Path -LiteralPath $env:TESTD_OUTPUT_GATE)) { Start-Sleep -Milliseconds 50 }; ",
					"[Console]::Out.WriteLine('ready'); [Console]::Error.WriteLine('problem'); Start-Sleep -Seconds 30"
				),
			],
		);
		let mut spec =
			LaunchSpec::new(program, vec![Entry::new("app.example", target.local_addr().unwrap().to_string())]);
		spec.args = args.into_iter().map(String::from).collect();
		spec.env.push(("TESTD_OUTPUT_GATE".into(), gate.to_str().unwrap().into()));
		let (config, host) = output_test_host().await;
		let mut updates = book.state_changes();
		let task = tokio::spawn(run_launch(Arc::clone(&book), spec, config, stop, rebind, state));
		tokio::time::timeout(Duration::from_secs(15), async {
			loop {
				updates.changed().await.unwrap();
				if book.list()[0].states.iter().any(|entry| entry.state == EntryState::Confirmed) {
					break;
				}
			}
		})
		.await
		.expect("launch did not finish startup");
		updates.borrow_and_update();
		std::fs::write(gate, b"ready").unwrap();
		tokio::time::timeout(Duration::from_secs(15), async {
			loop {
				updates.changed().await.unwrap();
				let view = book.list().remove(0);
				if view.logs.len() == 2 {
					assert!(view.running, "output must update before the command exits");
					break;
				}
			}
		})
		.await
		.expect("command output did not notify the dashboard");
		book.stop("one").unwrap();
		tokio::time::timeout(Duration::from_secs(15), task).await.unwrap().unwrap();
		host.abort();
		let view = book.list().remove(0);
		assert!(!view.running);
		assert!(
			view.logs
				.iter()
				.any(|log| matches!(log.stream, OutputStream::Stdout) && log.line == "ready")
		);
		assert!(
			view.logs
				.iter()
				.any(|log| matches!(log.stream, OutputStream::Stderr) && log.line == "problem")
		);
	}

	#[tokio::test]
	async fn a_saved_launch_retains_startup_diagnostics_and_trailing_output() {
		let dir = tempfile::Builder::new().prefix("testd project ").tempdir().unwrap();
		std::fs::write(dir.path().join("failure detail.bin"), b"failure-\xff\r\nlast-detail").unwrap();
		let book = Arc::new(book(dir.path().join("launches.json")));
		let mut definition = definition("one");
		#[cfg(unix)]
		let (program, args) =
			("sh", vec!["-c", "cat 'failure detail.bin' >&2; printf '%s' \"$TESTD_LAUNCH_MARKER\"; exit 7"]);
		#[cfg(windows)]
		let (program, args) = (
			"powershell",
			vec![
				"-NoProfile",
				"-NonInteractive",
				"-Command",
				concat!(
					"$b = [IO.File]::ReadAllBytes('failure detail.bin'); ",
					"[Console]::OpenStandardError().Write($b,0,$b.Length); ",
					"[Console]::Out.Write($env:TESTD_LAUNCH_MARKER); exit 7"
				),
			],
		);
		definition.program = program.into();
		definition.args = args.into_iter().map(String::from).collect();
		definition.cwd = Some(dir.path().to_str().unwrap().into());
		definition.env = vec![("TESTD_LAUNCH_MARKER".into(), "saved-environment".into())];
		definition.entries[0].target = "127.0.0.1:1".into();
		let saved = book.upsert(definition).unwrap();
		let (spec, askpass) = book.launch_spec(saved).unwrap();
		assert!(askpass.is_none());
		let (state, stop) = reserve_run(&book, RunPhase::Starting);
		let (_rebind, rebind) = mpsc::channel(1);
		let (config, host) = output_test_host().await;
		tokio::time::timeout(Duration::from_secs(30), run_launch(Arc::clone(&book), spec, config, stop, rebind, state))
			.await
			.expect("saved launch did not finish");
		host.abort();
		let view = book.list().remove(0);
		assert!(!view.running);
		assert_eq!(view.error.as_deref(), Some("command exited with status 7"));
		let stderr: Vec<_> = view
			.logs
			.iter()
			.filter(|log| log.stream == OutputStream::Stderr)
			.map(|log| log.line.as_str())
			.collect();
		assert_eq!(stderr, ["failure-�", "last-detail"]);
		assert!(
			view.logs
				.iter()
				.any(|log| log.stream == OutputStream::Stdout && log.line == "saved-environment")
		);
	}

	#[test]
	fn launch_phases_keep_the_existing_running_view() {
		let dir = tempfile::tempdir().unwrap();
		let book = Arc::new(book(dir.path().join("launches.json")));
		book.upsert(definition("one")).unwrap();
		let (state, mut stop) = reserve_run(&book, RunPhase::Starting);
		assert!(book.list()[0].running);

		record(&state, &LaunchEvent::Started { pid: 1 });
		assert_eq!(state.lock().unwrap().phase, RunPhase::Running);
		book.stop("one").unwrap();
		assert_eq!(state.lock().unwrap().phase, RunPhase::Stopping);
		stop.try_recv().unwrap();
		assert!(book.stop("one").is_err(), "draining the command must not permit another stop");
		assert!(book.start("one").is_err());
		assert!(book.delete("one").is_err());
		assert!(book.list()[0].running, "cleanup still owns the launch");

		record(&state, &LaunchEvent::Output { stream: OutputStream::Stderr, line: "last line".into() });
		record(&state, &LaunchEvent::Exited { code: Some(0) });
		let view = book.list().remove(0);
		assert!(!view.running);
		assert_eq!(view.logs[0].line, "last line");
		let json = serde_json::to_value(view).unwrap();
		assert_eq!(json["running"], false);
		assert!(json.get("phase").is_none(), "the public format remains unchanged");
		book.delete("one").unwrap();
	}

	#[test]
	fn late_started_events_do_not_undo_stopping_or_completion() {
		for phase in [RunPhase::Stopping, RunPhase::Finished] {
			let state = Arc::new(Mutex::new(RunState { phase, ..RunState::default() }));
			record(&state, &LaunchEvent::Started { pid: 1 });
			assert_eq!(state.lock().unwrap().phase, phase);
		}
	}

	#[test]
	fn completing_an_old_run_does_not_finish_its_replacement() {
		let dir = tempfile::tempdir().unwrap();
		let book = book(dir.path().join("launches.json"));
		let (old, _) = reserve_run(&book, RunPhase::Finished);
		let (replacement, _) = reserve_run(&book, RunPhase::Starting);
		book.finish(&old);
		assert_eq!(replacement.lock().unwrap().phase, RunPhase::Starting);
	}

	#[tokio::test]
	async fn rebind_is_only_accepted_while_running() {
		let dir = tempfile::tempdir().unwrap();
		let book = book(dir.path().join("launches.json"));
		for phase in [RunPhase::Starting, RunPhase::Stopping, RunPhase::Finished] {
			let (_state, _stop) = reserve_run(&book, phase);
			assert!(book.rebind("one", "app.example".into(), "127.0.0.1:3001".into()).await.is_err());
		}
	}

	#[tokio::test]
	async fn a_running_launch_forwards_rebind_and_returns_its_result() {
		let dir = tempfile::tempdir().unwrap();
		let book = book(dir.path().join("launches.json"));
		let (_state, _stop) = reserve_run(&book, RunPhase::Running);
		let (sender, mut requests) = mpsc::channel(1);
		book.running.lock().unwrap().get_mut("one").unwrap().rebind = sender;
		let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
			tokio::join!(book.rebind("one", "app.example".into(), "127.0.0.1:3001".into()), async {
				let request = requests.recv().await.unwrap();
				assert_eq!(request.domain, "app.example");
				assert_eq!(request.target, "127.0.0.1:3001");
				request.respond.send(Err("probe failed".into())).unwrap();
			})
		})
		.await
		.expect("rebind must receive a response");
		assert_eq!(result, Err("probe failed".into()));
	}

	#[test]
	fn a_failed_launch_retains_its_error_after_completion() {
		let state = Arc::new(Mutex::new(RunState { phase: RunPhase::Starting, ..RunState::default() }));
		record(&state, &LaunchEvent::Failed { message: "host unavailable".into() });
		record(&state, &LaunchEvent::Exited { code: None });
		let state = state.lock().unwrap();
		assert_eq!(state.phase, RunPhase::Finished);
		assert_eq!(state.error.as_deref(), Some("host unavailable"));
	}

	#[test]
	fn failed_probes_and_command_exits_remain_visible() {
		let state = Arc::new(Mutex::new(RunState::default()));
		let event = |error| LaunchEvent::State {
			domain: "app.example".into(),
			target: "127.0.0.1:3000".into(),
			state: EntryState::Configured,
			error,
		};
		record(&state, &event(Some("name is already registered".into())));
		record(&state, &event(None));
		record(&state, &LaunchEvent::Exited { code: None });
		assert_eq!(state.lock().unwrap().error.as_deref(), Some("name is already registered"));
		assert!(state.lock().unwrap().states[0].error.is_some());

		let state = Arc::new(Mutex::new(RunState::default()));
		record(&state, &LaunchEvent::Exited { code: Some(7) });
		assert_eq!(state.lock().unwrap().error.as_deref(), Some("command exited with status 7"));
	}

	#[test]
	fn omitting_the_id_assigns_one() {
		let dir = tempfile::tempdir().unwrap();
		let book = book(dir.path().join("launches.json"));
		let saved = book.upsert(definition("")).unwrap();
		assert!(!saved.id.is_empty());
	}
}
