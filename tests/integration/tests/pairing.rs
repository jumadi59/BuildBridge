#![allow(clippy::unwrap_used, clippy::expect_used)]
//! TLS with a private CA, fingerprint pinning and one-time pairing codes.

use jbb_client::{ApiClient, ClientError, Profile, ProfileStore, pair, pair_with_code};
use jbb_core::{JobState, Target};
use jbb_integration_tests::{
    ApiFixture, Harness, MANIFEST_YAML, TlsFixture, default_cfg, registry_with_mock, registry_with_snapshot_mock,
};
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use serde_json::json;

async fn setup() -> (Harness, TlsFixture) {
    let h = Harness::start_with(default_cfg(), registry_with_mock()).await;
    let tls = TlsFixture::start(&h).await;
    (h, tls)
}

#[tokio::test]
async fn pairing_pins_the_ca_and_yields_a_working_client() {
    let (h, tls) = setup().await;
    let code = h.db.create_pairing_code("laptop", 600).await.unwrap();
    let paired = pair(&tls.url, &tls.material.ca_fingerprint, &code.code).await.unwrap();
    assert_eq!(paired.client_name, "laptop");
    assert_eq!(paired.fingerprint, tls.material.ca_fingerprint);

    let client = ApiClient::with_ca(&tls.url, &paired.token, Some(&paired.ca_pem)).unwrap();
    assert_eq!(client.worker().await.unwrap().name, "jbb-tls-agent");
    // The token created by pairing is a normal, revocable client token.
    let id =
        h.db.list_clients()
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.name == "laptop")
            .unwrap()
            .id;
    h.db.revoke_client(id).await.unwrap();
    assert!(client.worker().await.unwrap_err().is_auth());
}

#[tokio::test]
async fn fingerprint_accepts_colon_separated_uppercase_input() {
    let (h, tls) = setup().await;
    let code = h.db.create_pairing_code("c", 600).await.unwrap();
    let fp = tls.material.ca_fingerprint.to_uppercase();
    let colons: Vec<String> = fp
        .as_bytes()
        .chunks(2)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect();
    pair(&tls.url, &colons.join(":"), &code.code).await.unwrap();
}

#[tokio::test]
async fn wrong_fingerprint_is_refused_and_does_not_burn_the_code() {
    let (h, tls) = setup().await;
    let code = h.db.create_pairing_code("laptop", 600).await.unwrap();
    let err = pair(&tls.url, &"0".repeat(64), &code.code).await.unwrap_err();
    assert!(matches!(err, ClientError::Integrity(_)), "{err:?}");
    assert!(h.db.list_clients().await.unwrap().iter().all(|c| c.name != "laptop"));
    // The code never left the client, so it still works with the right fingerprint.
    pair(&tls.url, &tls.material.ca_fingerprint, &code.code).await.unwrap();

    let err = pair(&tls.url, "not-a-fingerprint", &code.code).await.unwrap_err();
    assert!(matches!(err, ClientError::InvalidInput(_)));
}

#[tokio::test]
async fn codes_are_single_use_and_expire() {
    let (h, tls) = setup().await;
    let fp = &tls.material.ca_fingerprint;
    let code = h.db.create_pairing_code("once", 600).await.unwrap();
    pair(&tls.url, fp, &code.code).await.unwrap();
    let err = pair(&tls.url, fp, &code.code).await.unwrap_err();
    assert_eq!(err.api_code(), Some("unauthorized"), "{err:?}");

    let stale = h.db.create_pairing_code("stale", 0).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    assert!(pair(&tls.url, fp, &stale.code).await.unwrap_err().is_auth());
}

#[tokio::test]
async fn repeated_wrong_codes_are_rate_limited() {
    let (h, tls) = setup().await;
    let fp = &tls.material.ca_fingerprint;
    for _ in 0..5 {
        let err = pair(&tls.url, fp, "AAAA-BBBB").await.unwrap_err();
        assert_eq!(err.api_code(), Some("unauthorized"));
    }
    // Even the right code is refused while locked out.
    let good = h.db.create_pairing_code("late", 600).await.unwrap();
    let err = pair(&tls.url, fp, &good.code).await.unwrap_err();
    assert!(matches!(&err, ClientError::Api { status: 429, .. }), "{err:?}");
}

#[tokio::test]
async fn only_the_pinned_ca_is_trusted() {
    let (h, tls) = setup().await;
    let token = h.db.create_client("direct").await.unwrap().1;
    // System trust store: the private CA is unknown, so the connection fails.
    let plain = ApiClient::new(&tls.url, &token).unwrap();
    assert!(plain.worker().await.unwrap_err().is_transport());
    // A different CA does not validate this server either.
    let other_dir = tempfile::tempdir().unwrap();
    let other = jbb_server::TlsMaterial::load_or_create(other_dir.path(), &[]).unwrap();
    let wrong = ApiClient::with_ca(&tls.url, &token, Some(&other.ca_pem)).unwrap();
    assert!(wrong.worker().await.unwrap_err().is_transport());
    // The right CA works.
    let ok = ApiClient::with_ca(&tls.url, &token, Some(&tls.material.ca_pem)).unwrap();
    ok.worker().await.unwrap();
}

#[tokio::test]
async fn pairing_is_unavailable_over_plain_http_and_needs_https_urls() {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    let r = api
        .raw()
        .get(format!("{}/api/v1/pair/ca", api.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let err = pair(&api.url, &"0".repeat(64), "AAAA-BBBB").await.unwrap_err();
    assert!(matches!(err, ClientError::InvalidInput(_)));
}

#[tokio::test]
async fn full_build_with_snapshot_over_tls_using_a_saved_profile() {
    let h = Harness::start_with(default_cfg(), registry_with_snapshot_mock()).await;
    let tls = TlsFixture::start(&h).await;
    let code = h.db.create_pairing_code("ci", 600).await.unwrap();
    let paired = pair(&tls.url, &tls.material.ca_fingerprint, &code.code).await.unwrap();

    let store_dir = tempfile::tempdir().unwrap();
    let store = ProfileStore::new(store_dir.path());
    store
        .save(
            &Profile {
                name: "mac".into(),
                url: tls.url.clone(),
                ca_pem: Some(paired.ca_pem.clone()),
                fingerprint: Some(paired.fingerprint.clone()),
            },
            &paired.token,
        )
        .unwrap();
    let (profile, token) = store.load("mac").unwrap();
    let c = profile.client(&token).unwrap();

    c.register_project(MANIFEST_YAML).await.unwrap();
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("a.swift"), vec![b'x'; 300_000]).unwrap();
    let out = tempfile::tempdir().unwrap();
    let archive = out.path().join("s.tar.zst");
    let packed = pack_dir(src.path(), &archive, &PackOptions::default()).unwrap();
    let (job, _) = c
        .create_job(
            "tls-1",
            &CreateJobRequest {
                project_id: "native-fixture".into(),
                target: Target::Build,
                version: None,
                build_number: None,
                snapshot_sha256: None,
                adapter_options: Some(json!({"lines": 5})),
            },
        )
        .await
        .unwrap();
    c.upload_snapshot(job.id, &archive, &packed.sha256, packed.compressed_bytes)
        .await
        .unwrap();
    c.commit_job(job.id, None).await.unwrap();
    let done = h.wait_terminal(job.id).await;
    assert_eq!(done.state, JobState::Completed, "{:?}", done.error_message);
}

#[tokio::test]
async fn pairing_with_only_the_short_code_needs_no_fingerprint() {
    let (h, tls) = setup().await;
    let code = h.db.create_pairing_code("typed", 120).await.unwrap();
    // Typed by a person: lower case, no dash.
    let typed = code.code.replace('-', "").to_lowercase();
    let paired = pair_with_code(&tls.url, &typed).await.unwrap();
    assert_eq!(paired.client_name, "typed");
    assert_eq!(paired.fingerprint, tls.material.ca_fingerprint);
    let client = ApiClient::with_ca(&tls.url, &paired.token, Some(&paired.ca_pem)).unwrap();
    assert_eq!(client.worker().await.unwrap().name, "jbb-tls-agent");
    // Single use.
    assert!(pair_with_code(&tls.url, &code.code).await.unwrap_err().is_auth());
}

#[tokio::test]
async fn wrong_short_code_is_rejected_and_does_not_burn_the_real_one() {
    let (h, tls) = setup().await;
    let code = h.db.create_pairing_code("laptop", 120).await.unwrap();
    let err = pair_with_code(&tls.url, "AAAA-AAAA").await.unwrap_err();
    assert_eq!(err.api_code(), Some("unauthorized"), "{err:?}");
    assert!(h.db.list_clients().await.unwrap().iter().all(|c| c.name != "laptop"));
    pair_with_code(&tls.url, &code.code).await.unwrap();
    assert!(matches!(
        pair_with_code(&tls.url, "short").await.unwrap_err(),
        ClientError::InvalidInput(_)
    ));
}

#[tokio::test]
async fn a_worker_with_another_ca_cannot_pair_a_code_it_does_not_know() {
    // Stand-in for a man in the middle: a different worker/CA that never issued this code.
    let (h1, tls1) = setup().await;
    let (_h2, tls2) = setup().await;
    let code = h1.db.create_pairing_code("victim", 120).await.unwrap();
    let err = pair_with_code(&tls2.url, &code.code).await.unwrap_err();
    assert!(err.is_auth(), "{err:?}");
    // The code was not sent anywhere useful and still works with the genuine worker.
    pair_with_code(&tls1.url, &code.code).await.unwrap();
}

#[tokio::test]
async fn a_proof_made_for_another_certificate_is_refused() {
    let (h, tls) = setup().await;
    let code = h.db.create_pairing_code("relay", 120).await.unwrap();
    let key = jbb_security::hash_pairing_code(&jbb_security::normalize_pairing_code(&code.code).unwrap());
    let nonce = jbb_security::pairing_nonce().unwrap();
    let http = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap();
    let send = |fp: String| {
        let body = json!({"nonce": nonce, "proof": jbb_security::pairing_proof(&key, "client", &fp, &nonce)});
        let http = http.clone();
        let url = format!("{}/api/v1/pair/proof", tls.url);
        async move { http.post(url).json(&body).send().await.unwrap().status().as_u16() }
    };
    // A relayed proof computed for the attacker's own CA fingerprint does not match the real worker's.
    assert_eq!(send("0".repeat(64)).await, 401);
    assert!(h.db.list_clients().await.unwrap().iter().all(|c| c.name != "relay"));
    assert_eq!(send(tls.material.ca_fingerprint.clone()).await, 200);
}

#[tokio::test]
async fn an_address_the_certificate_does_not_cover_is_explained_not_reported_as_a_dead_network() {
    // 127.0.0.2 is loopback on Linux and Windows but not on a stock macOS: skip where it cannot be bound.
    // Listening on it (not on a wildcard) keeps the test off the network, so Windows Firewall never asks.
    if std::net::TcpListener::bind("127.0.0.2:0").is_err() {
        eprintln!("skipped: 127.0.0.2 cannot be bound on this machine");
        return;
    }
    let h = Harness::start_with(default_cfg(), registry_with_mock()).await;
    let tls = TlsFixture::start_on(&h, "127.0.0.2").await;
    let port = tls.url.rsplit(':').next().unwrap().to_string();
    let probe: std::net::SocketAddr = format!("127.0.0.2:{port}").parse().unwrap();
    if std::net::TcpStream::connect_timeout(&probe, std::time::Duration::from_millis(500)).is_err() {
        eprintln!("skipped: 127.0.0.2 is not reachable on this machine");
        return;
    }
    let client = ApiClient::with_ca(
        &format!("https://127.0.0.2:{port}"),
        "jbb_x",
        Some(&tls.material.ca_pem),
    )
    .unwrap();
    let err = client.worker().await.unwrap_err();
    let text = err.to_string();
    assert!(err.is_transport(), "{text}");
    assert!(text.contains("does not cover this address"), "{text}");
    assert!(text.contains("jbb-agent tls status"), "{text}");
    // Control: an address the certificate does cover reaches the API (a second fixture on 127.0.0.1,
    // since the first one listens on 127.0.0.2 only to stay off the network).
    let covered = TlsFixture::start(&h).await;
    let ok = ApiClient::with_ca(&covered.url, "jbb_x", Some(&covered.material.ca_pem)).unwrap();
    assert!(
        ok.worker().await.unwrap_err().is_auth(),
        "reaches the API (token is not valid)"
    );
}
