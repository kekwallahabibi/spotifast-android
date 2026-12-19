//! Live integration tests against real HTTPS hosts.
//!
//! These exercise the full stack: TCP, TLS 1.3 handshake, X.509 chain
//! verification against the system trust store, and HTTP/1.1.

use std::io::{Read, Write};

use spotifast_net::{
    http::HttpClient,
    tls13::{TlsConfig, TlsStream},
    x509::TrustStore,
    NetError,
};

#[test]
fn live_tls_handshake_and_http1_apresolve() {
    let mut stream = TlsStream::connect("apresolve.spotify.com", 443, &TlsConfig::default())
        .expect("TLS 1.3 handshake with apresolve.spotify.com");
    assert!(!stream.peer_certificates().is_empty());
    stream
        .write_all(
            b"GET /?type=accesspoint HTTP/1.1\r\nHost: apresolve.spotify.com\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&chunk[..n]),
            // Some servers close the TCP socket without a TLS close_notify.
            Err(_) if !response.is_empty() => break,
            Err(err) => panic!("read failed: {err}"),
        }
    }
    let text = String::from_utf8_lossy(&response);
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "unexpected response: {}",
        &text[..text.len().min(120)]
    );
    assert!(text.contains("accesspoint"), "missing accesspoint JSON");
}

#[test]
fn live_http_client_apresolve_reuses_pool() {
    let client = HttpClient::new();
    let url = "https://apresolve.spotify.com/?type=accesspoint";
    let first = client.get(url, &[]).expect("GET apresolve");
    assert_eq!(first.status, 200);
    assert!(first.text().unwrap().contains("accesspoint"));
    let second = client.get(url, &[]).expect("second GET apresolve");
    assert_eq!(second.status, 200);
    assert!(
        client.pool_hits() >= 1,
        "expected a keep-alive pool hit (hits={}, misses={})",
        client.pool_hits(),
        client.pool_misses()
    );
}

#[test]
fn live_http_client_accounts_spotify() {
    let client = HttpClient::new();
    let response = client
        .get("https://accounts.spotify.com/", &[])
        .expect("GET accounts.spotify.com");
    assert!(
        (200..500).contains(&response.status),
        "unexpected status {}",
        response.status
    );
}

#[test]
fn live_hostname_mismatch_fails_cert_verify() {
    let stream = TlsStream::connect("apresolve.spotify.com", 443, &TlsConfig::default())
        .expect("TLS handshake");
    let chain: Vec<Vec<u8>> = stream.peer_certificates().to_vec();
    let store = TrustStore::load_system().expect("system trust store");
    // The genuine hostname passes.
    store
        .verify_chain(&chain, "apresolve.spotify.com")
        .expect("genuine hostname must verify");
    // A hostname the certificate does not cover must fail with CertVerify.
    let err = store
        .verify_chain(&chain, "definitely-not-apresolve.example.invalid")
        .expect_err("hostname mismatch must fail");
    assert!(
        matches!(err, NetError::CertVerify(_)),
        "expected CertVerify, got {err:?}"
    );
}
