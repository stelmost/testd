use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::net::UdpSocket;

use super::start_resolution_probe;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolution_probe_serves_until_dropped_and_preserves_an_existing_listener() {
	let answer = Ipv4Addr::new(127, 0, 0, 2);
	let probe = start_resolution_probe("test", answer)
		.await
		.unwrap()
		.expect("the diagnostic DNS port must be free for this test");
	let address = probe.listen_addr();
	assert!(start_resolution_probe("test", Ipv4Addr::LOCALHOST).await.unwrap().is_none());

	/* A single IN A question for testd.test, with transaction ID 1. */
	let query = b"\x00\x01\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x05testd\x04test\x00\x00\x01\x00\x01";
	let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	client.connect(address).await.unwrap();
	client.send(query).await.unwrap();
	let mut reply = [0; 512];
	let length = tokio::time::timeout(Duration::from_secs(2), client.recv(&mut reply))
		.await
		.expect("the DNS server must keep serving after startup returns")
		.unwrap();
	assert_eq!(&reply[..2], &query[..2]);
	assert_eq!(reply[3] & 0x0f, 0, "the DNS answer must succeed");
	assert_eq!(&reply[6..8], &[0, 1], "the dashboard must have one A answer");
	assert_eq!(&reply[length - 4..length], &answer.octets());

	drop(probe);
	tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			match UdpSocket::bind(address).await {
				Ok(_) => break,
				Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
					tokio::time::sleep(Duration::from_millis(10)).await;
				},
				Err(error) => panic!("rebind the diagnostic DNS port: {error}"),
			}
		}
	})
	.await
	.expect("dropping the probe must release the DNS port");
}
