//! The PRODUCTION socket type (`DhanFeedSocketImpl`) over real TLS (`wss://`)
//! against a fake server on loopback (2026-12-24).
//!
//! `ws_fake_dhan_server_end_to_end.rs` runs the same type over plain `ws://`,
//! where the TLS connector is built and then ignored. This file covers what
//! that leaves out: the trust check, the ALPN each endpoint offers, and frames
//! crossing TLS records (one is larger than a 16 KiB record).
//!
//! The client settings are cached once per process and read their roots from
//! the system store, so each case runs in a child process of this test binary
//! with `SSL_CERT_FILE` naming the one certificate it may trust.
//!
//! **Honest limit:** loopback and a local certificate; the vendor's own server
//! and certificate chain are not exercised.

use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::connection::{DhanFeedSocketImpl, DhanSocketParams};
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_core::websocket::pool_supervisor::{
    DhanFeedSocket, SocketEvent, SubscribeInstrument,
};
use tokio_tungstenite::tungstenite::{self, Message};
use zeroize::Zeroizing;

/// The server's certificate, the same bytes as `TEST_CERT_DER` in the app
/// crate's `cov_rest_rtt_orders.rs`: self-signed, IP 127.0.0.1, to 2126.
const SERVER_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBtTCCAVqgAwIBAgIUfjV7e5l7DbKaKHhLOG3CXoKjbKYwCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJMTI3LjAuMC4xMCAXDTI2MTEyODA2MDI0MloYDzIxMjYxMTA0
MDYwMjQyWjAUMRIwEAYDVQQDDAkxMjcuMC4wLjEwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAASTnW87jNLWPDWaaz1RtdeAA6V4Rc7HummCxXunh5qpMaK2W1xXZVTJ
pQLI9h8rB+fL+cdcDI05myoUUu2I0t5lo4GHMIGEMB0GA1UdDgQWBBSeDFQk8sy9
QemUweKsy66CPpEKVTAfBgNVHSMEGDAWgBSeDFQk8sy9QemUweKsy66CPpEKVTAP
BgNVHREECDAGhwR/AAABMAwGA1UdEwEB/wQCMAAwDgYDVR0PAQH/BAQDAgeAMBMG
A1UdJQQMMAoGCCsGAQUFBwMBMAoGCCqGSM49BAMCA0kAMEYCIQChbops4USuonoH
RMOBKzEU+tnuManTp078CJ65d2J6ZQIhAMeUViFTbeUEAR7F/Z3NN312sMSP3fJn
gG2jrWXXMPcR
-----END CERTIFICATE-----
";

/// Another self-signed certificate for the same address. A client that trusts
/// only this one must refuse the server.
const OTHER_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBkTCCATagAwIBAgIUeR6af09/z9zt6TT865fsGXfSgl8wCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJMTI3LjAuMC4xMCAXDTI2MTIyNDE0MDMzNVoYDzIxMjYxMTMw
MTQwMzM1WjAUMRIwEAYDVQQDDAkxMjcuMC4wLjEwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAARn9ltOFsBsnb0DrRUcwADrTetUevHjtnPN0GKmn98lhAtJOrILI067
qmVEIUXO7ZaACtEXq44HQSNFTKs5i8/2o2QwYjAdBgNVHQ4EFgQU3XdYpLemCCHo
8Iad9Hkf73uTDt4wHwYDVR0jBBgwFoAU3XdYpLemCCHo8Iad9Hkf73uTDt4wDwYD
VR0TAQH/BAUwAwEB/zAPBgNVHREECDAGhwR/AAABMAoGCCqGSM49BAMCA0kAMEYC
IQDwi+omEtCUEecEHZQ7CcrWERFFCc1jxt+LaNzX6wvvrAIhAMM4zFp3rCqVf05I
W1P523CI2q/diGEPYere2KNtskG6
-----END CERTIFICATE-----
";

/// The PKCS#8 private key of [`SERVER_CERT_PEM`] (DER). Test-only, loopback only.
const TEST_KEY_DER: &[u8] = &[
    0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02,
    0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30, 0x6b, 0x02,
    0x01, 0x01, 0x04, 0x20, 0xfe, 0x37, 0xcc, 0xbc, 0x5a, 0x01, 0xef, 0x97, 0xd2, 0xb3, 0x7a, 0x96,
    0x42, 0xba, 0xab, 0xa0, 0x35, 0x4a, 0x6c, 0x42, 0x08, 0x88, 0xa0, 0x6c, 0x5b, 0xd5, 0x73, 0xaf,
    0x39, 0xd0, 0x99, 0xf4, 0xa1, 0x44, 0x03, 0x42, 0x00, 0x04, 0x93, 0x9d, 0x6f, 0x3b, 0x8c, 0xd2,
    0xd6, 0x3c, 0x35, 0x9a, 0x6b, 0x3d, 0x51, 0xb5, 0xd7, 0x80, 0x03, 0xa5, 0x78, 0x45, 0xce, 0xc7,
    0xba, 0x69, 0x82, 0xc5, 0x7b, 0xa7, 0x87, 0x9a, 0xa9, 0x31, 0xa2, 0xb6, 0x5b, 0x5c, 0x57, 0x65,
    0x54, 0xc9, 0xa5, 0x02, 0xc8, 0xf6, 0x1f, 0x2b, 0x07, 0xe7, 0xcb, 0xf9, 0xc7, 0x5c, 0x0c, 0x8d,
    0x39, 0x9b, 0x2a, 0x14, 0x52, 0xed, 0x88, 0xd2, 0xde, 0x65,
];

/// Set in the child process only; the child tests do nothing without it.
const CHILD_ENV: &str = "TV_WS_TLS_TEST_CHILD";
/// Printed by a child that reached its last line.
const CHILD_DONE: &str = "ws-tls-child-done";
/// Bound on every blocking read of the server and every wait of the client.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// Tickers in the big frame: 1,200 x 16 bytes is over one 16 KiB TLS record.
const BIG_FRAME_TICKS: u32 = 1_200;

/// What the server saw on one connection.
struct Seen {
    /// The protocol the two sides agreed on; the server offers `h2` and
    /// `http/1.1`, so `None` means the client offered nothing.
    alpn: Option<Vec<u8>>,
    subscribe: String,
}

fn server_config() -> Arc<rustls::ServerConfig> {
    let cert = CertificateDer::from_pem_slice(SERVER_CERT_PEM.as_bytes()).expect("server cert");
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(TEST_KEY_DER.to_vec()));
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("safe default TLS protocol versions")
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .expect("the embedded certificate and key match");
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Arc::new(config)
}

/// Accepts one connection on its own thread: TLS, the WebSocket upgrade, one
/// subscribe message, then `frames`, then reads until the client closes.
/// `None` when the TLS handshake or the upgrade failed.
fn serve_one(frames: Vec<Vec<u8>>) -> (u16, JoinHandle<Option<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let server = std::thread::spawn(move || {
        let (tcp, _peer): (TcpStream, _) = listener.accept().expect("accept");
        tcp.set_read_timeout(Some(STEP_TIMEOUT)).expect("timeout");
        let tls = rustls::ServerConnection::new(server_config()).expect("server connection");
        let mut ws = tungstenite::accept(rustls::StreamOwned::new(tls, tcp)).ok()?;
        let alpn = ws.get_ref().conn.alpn_protocol().map(<[u8]>::to_vec);
        let subscribe = loop {
            match ws.read().ok()? {
                Message::Text(text) => break text.as_str().to_string(),
                _ => continue,
            }
        };
        for frame in frames {
            ws.send(Message::Binary(frame.into())).ok()?;
        }
        while ws.read().is_ok() {}
        Some(Seen { alpn, subscribe })
    });
    (port, server)
}

fn socket(endpoint: DhanEndpointType, port: u16) -> impl DhanFeedSocket {
    DhanFeedSocketImpl::new(
        DhanSocketParams::new(
            endpoint,
            format!("wss://127.0.0.1:{port}"),
            "1000000001".to_string(),
        ),
        || Some(Zeroizing::new("test.jwt.token".to_string())),
    )
}

/// `count` 16-byte ticker packets (code 2, NSE_FNO) stacked in one frame.
fn tickers(first_id: u32, count: u32) -> Vec<u8> {
    let mut frame = Vec::new();
    for id in first_id..first_id + count {
        let mut packet = [0u8; 16];
        packet[0] = 2;
        packet[1..3].copy_from_slice(&16u16.to_le_bytes());
        packet[3] = 2;
        packet[4..8].copy_from_slice(&id.to_le_bytes());
        packet[8..12].copy_from_slice(&100.25_f32.to_le_bytes());
        packet[12..16].copy_from_slice(&1_700_000_000u32.to_le_bytes());
        frame.extend_from_slice(&packet);
    }
    frame
}

/// One depth-200 bid packet (code 41, NSE_FNO) with `rows` levels.
fn depth_200(id: u32, rows: u32) -> Vec<u8> {
    let len = 12 + 16 * u16::try_from(rows).expect("rows");
    let mut packet = vec![0u8; usize::from(len)];
    packet[0..2].copy_from_slice(&len.to_le_bytes());
    packet[2] = 41;
    packet[3] = 2;
    packet[4..8].copy_from_slice(&id.to_le_bytes());
    packet[8..12].copy_from_slice(&rows.to_le_bytes());
    packet
}

/// Dials, subscribes and reads `frames` back through the production socket.
async fn round_trip(endpoint: DhanEndpointType, frames: Vec<Vec<u8>>) -> Seen {
    let (port, server) = serve_one(frames.clone());
    let mut socket = socket(endpoint, port);
    assert!(
        socket.connect().await.is_ok(),
        "{endpoint:?}: dial over TLS"
    );
    let wrote = socket
        .send_subscribe(&[SubscribeInstrument {
            security_id: 52_432,
            segment: ExchangeSegment::NseFno,
        }])
        .await;
    assert!(wrote.is_ok(), "{endpoint:?}: the subscribe is written");
    let mut got: Vec<Vec<u8>> = Vec::new();
    while got.len() < frames.len() {
        match tokio::time::timeout(STEP_TIMEOUT, socket.recv())
            .await
            .expect("a frame in time")
        {
            SocketEvent::Frame(bytes) => got.push(bytes.to_vec()),
            SocketEvent::KeepAlive => {}
            SocketEvent::Closed { code } => panic!("{endpoint:?}: closed early: {code:?}"),
        }
    }
    assert!(got == frames, "{endpoint:?}: every frame, byte for byte");
    let _ = socket.close(|_frame| {}).await;
    server
        .join()
        .expect("server thread")
        .expect("handshake and upgrade")
}

/// Child: trusts the server. The main feed offers `http/1.1`; depth-200 offers
/// nothing, which is the setting that ended two weeks of resets in April 2026.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_trusted_server_round_trips_with_each_endpoints_alpn() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let main_feed = round_trip(
        DhanEndpointType::MainFeed,
        vec![
            tickers(1, 1),
            tickers(2, BIG_FRAME_TICKS),
            tickers(9_000, 1),
        ],
    )
    .await;
    assert_eq!(main_feed.alpn.as_deref(), Some(&b"http/1.1"[..]));
    assert!(main_feed.subscribe.contains("\"52432\""));

    let depth = round_trip(
        DhanEndpointType::Depth200,
        vec![depth_200(52_432, 200), depth_200(52_432, 1)],
    )
    .await;
    assert_eq!(depth.alpn, None, "depth-200 must offer no ALPN protocol");
    assert!(depth.subscribe.contains("\"52432\""));
    println!("{CHILD_DONE}");
}

/// Child: does not trust the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_untrusted_server_is_a_failed_dial() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let (port, server) = serve_one(Vec::new());
    let mut socket = socket(DhanEndpointType::MainFeed, port);
    assert!(
        socket.connect().await.is_err(),
        "a server we do not trust must not be connected to"
    );
    assert_eq!(
        socket.last_dial_failure_reason(),
        "connect",
        "refused in the handshake, not for want of any root certificate"
    );
    assert!(
        server.join().expect("server thread").is_none(),
        "no upgrade, so the token in the URL never left this side"
    );
    println!("{CHILD_DONE}");
}

/// Runs one child test with `trusted_pem` as its only trusted certificate.
/// `Err` holds its output when it failed or never reached its last line.
fn run_child(test: &str, trusted_pem: &str) -> Result<(), String> {
    let path = std::env::temp_dir().join(format!("tv-ws-tls-{}-{test}.pem", std::process::id()));
    std::fs::write(&path, trusted_pem).expect("write the trusted certificate");
    let out = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", test, "--nocapture"])
        .env(CHILD_ENV, "1")
        .env("SSL_CERT_FILE", &path)
        .env_remove("SSL_CERT_DIR")
        .output()
        .expect("run the child");
    let _ = std::fs::remove_file(&path);
    let stdout = String::from_utf8_lossy(&out.stdout);
    if out.status.success() && stdout.contains(CHILD_DONE) {
        return Ok(());
    }
    Err(format!(
        "{test} failed in its child process:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    ))
}

#[test]
fn production_socket_carries_frames_intact_over_tls_with_the_right_alpn() {
    let child = run_child(
        "child_trusted_server_round_trips_with_each_endpoints_alpn",
        SERVER_CERT_PEM,
    );
    assert!(child.is_ok(), "{}", child.unwrap_err());
}

#[test]
fn production_socket_refuses_a_server_it_does_not_trust() {
    let child = run_child("child_untrusted_server_is_a_failed_dial", OTHER_CERT_PEM);
    assert!(child.is_ok(), "{}", child.unwrap_err());
}
