use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;

const READINESS_TIMEOUT: Duration = Duration::from_secs(3);

/// Resolve through the native OS path, including NRPT, hosts entries, and caches.
pub fn resolve_via_os(name: &str) -> Option<Vec<IpAddr>> {
	let mut addresses: Vec<_> = (name, 443).to_socket_addrs().ok()?.map(|address| address.ip()).collect();
	addresses.sort();
	addresses.dedup();
	(!addresses.is_empty()).then_some(addresses)
}

fn matches_answer(addresses: Option<Vec<IpAddr>>, expected: Ipv4Addr) -> bool {
	addresses.is_some_and(|addresses| {
		!addresses.is_empty() && addresses.iter().all(|address| *address == IpAddr::V4(expected))
	})
}

/// One worker bounds outstanding OS calls even when Windows DNS or PowerShell stalls.
pub(super) struct ReadinessProbe {
	requests: SyncSender<SyncSender<bool>>,
}

impl ReadinessProbe {
	pub(super) fn new(tld: &str, listen_addr: SocketAddr, answer_addr: Ipv4Addr) -> io::Result<Self> {
		let tld = tld.to_owned();
		let dashboard = format!("testd.{tld}");
		Self::start(move || {
			testd_setup::is_os_resolver_configured(&tld, listen_addr)
				&& matches_answer(resolve_via_os(&dashboard), answer_addr)
		})
	}

	pub(super) fn start(check: impl Fn() -> bool + Send + 'static) -> io::Result<Self> {
		let (requests, receive) = mpsc::sync_channel::<SyncSender<bool>>(1);
		std::thread::Builder::new().name("testd-dns-health".into()).spawn(move || {
			while let Ok(reply) = receive.recv() {
				let ready = check();
				/* A timeout drops the receiver; a late result must not update health. */
				let _ = reply.send(ready);
			}
		})?;
		Ok(Self { requests })
	}

	pub(super) fn check(&self) -> bool {
		self.check_with_timeout(READINESS_TIMEOUT)
	}

	fn check_with_timeout(&self, timeout: Duration) -> bool {
		let (reply, receive) = mpsc::sync_channel(1);
		if self.requests.try_send(reply).is_err() {
			return false;
		}
		receive.recv_timeout(timeout).unwrap_or(false)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::Arc;
	use std::sync::atomic::{AtomicUsize, Ordering};

	#[test]
	fn readiness_requires_only_the_configured_answer_address() {
		let expected = Ipv4Addr::new(127, 0, 0, 2);
		assert!(matches_answer(Some(vec![IpAddr::V4(expected)]), expected));
		for addresses in [
			None,
			Some(vec![]),
			Some(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
			Some(vec![IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)]),
			Some(vec![IpAddr::V4(expected), "192.0.2.1".parse().unwrap()]),
		] {
			assert!(!matches_answer(addresses, expected));
		}
	}

	#[test]
	fn readiness_worker_publishes_live_results() {
		let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let observed = Arc::clone(&ready);
		let probe = ReadinessProbe::start(move || observed.load(Ordering::SeqCst)).unwrap();
		assert!(!probe.check());
		ready.store(true, Ordering::SeqCst);
		assert!(probe.check());
		ready.store(false, Ordering::SeqCst);
		assert!(!probe.check());
	}

	#[test]
	fn stalled_native_checks_time_out_with_a_bounded_queue() {
		let calls = Arc::new(AtomicUsize::new(0));
		let observed = Arc::clone(&calls);
		let (release, wait) = mpsc::channel();
		let (entered, started) = mpsc::channel();
		let probe = ReadinessProbe::start(move || {
			observed.fetch_add(1, Ordering::SeqCst);
			entered.send(()).unwrap();
			wait.recv_timeout(Duration::from_secs(5)).unwrap();
			true
		})
		.unwrap();
		let timeout = Duration::from_millis(20);
		let before = std::time::Instant::now();
		assert!(!probe.check_with_timeout(timeout));
		assert!(before.elapsed() < Duration::from_secs(1));
		started.recv_timeout(Duration::from_secs(1)).unwrap();
		assert!(!probe.check_with_timeout(timeout));
		assert!(!probe.check_with_timeout(timeout));
		assert_eq!(calls.load(Ordering::SeqCst), 1, "a stalled call must not create more workers");
		release.send(()).unwrap();
		started.recv_timeout(Duration::from_secs(1)).unwrap();
		release.send(()).unwrap();
	}
}
