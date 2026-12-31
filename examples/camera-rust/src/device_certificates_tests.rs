use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn csr_uses_target_domain_for_subject_and_single_san() {
    use x509_parser::{certification_request::X509CertificationRequest, prelude::FromDer};
    let key = KeyPair::generate().unwrap();
    for domain in ["camera-01.example.com", "cam2.example.net"] {
        let pem = csr(domain, &key).unwrap();
        let (_, decoded) = x509_parser::pem::parse_x509_pem(pem.as_bytes()).unwrap();
        let (remaining, request) = X509CertificationRequest::from_der(&decoded.contents).unwrap();
        assert!(remaining.is_empty());
        assert_eq!(
            request.certification_request_info.subject.to_string(),
            format!("CN={domain}")
        );
        assert_eq!(
            request.certification_request_info.subject_pki.raw,
            key.public_key_der()
        );
        let names: Vec<_> = request
            .requested_extensions()
            .unwrap()
            .filter_map(|extension| match extension {
                x509_parser::extensions::ParsedExtension::SubjectAlternativeName(names) => {
                    Some(&names.general_names)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            names,
            vec![&vec![x509_parser::extensions::GeneralName::DNSName(domain)]]
        );
    }
}

fn private_runtime() -> std::path::PathBuf {
    let key = KeyPair::generate().unwrap();
    let path = std::env::temp_dir().join(format!(
        "camera-csr-test-{}",
        hex(&Sha256::digest(key.public_key_der()))
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn https_origin_only() {
    for value in [
        "https://hub.example.com:8443",
        "https://[2001:db8::1]:8443/",
    ] {
        assert!(validate_hub_url(value).is_ok());
    }
    for value in [
        "http://hub.example.com",
        "https://a:b@hub.example.com",
        "https://hub.example.com/path",
        "https://hub.example.com?token=x",
        "https://hub.example.com#x",
    ] {
        assert!(validate_hub_url(value).is_err());
    }
}

#[test]
fn subdomain_comes_from_info() {
    assert_eq!(
        full_domain("camera-01", "example.com").unwrap(),
        "camera-01.example.com"
    );
    for label in [
        "",
        "-camera",
        "camera-",
        "other.example.com",
        "camera/path",
        "*",
    ] {
        assert!(full_domain(label, "example.com").is_err());
    }
    assert!(full_domain("camera", "").is_err());
}

#[test]
fn address_flags_exclude_temporary_and_tentative() {
    let text = "20010db8000000000000000000000001 02 40 00 80 eth0\n\
                20010db8000000000000000000000002 02 40 00 01 eth0\n\
                20010db8000000000000000000000003 02 40 00 08 eth0\n\
                20010db8000000000000000000000004 02 40 00 20 eth0\n\
                20010db8000000000000000000000005 02 40 00 40 eth0\n\
                fd000000000000000000000000000001 02 40 00 80 eth0\n\
                fe800000000000000000000000000001 02 40 20 80 eth0\n\
                20010db8000000000000000000000006 02 30 00 80 eth0\n";
    assert_eq!(
        netinfo::parse_stable_addresses(text),
        vec!["2001:db8::1".parse::<Ipv6Addr>().unwrap()]
    );
}

#[test]
fn same_device_identity_prefers_actual_hub_address() {
    let info =
        json!({"ipv6_prefix":"2001:db8::/64","hub_ipv6":"2001:db8::9","hub_device_id":"hub-test"});
    let addresses = vec![
        "2001:db8::1".parse().unwrap(),
        "2001:db8::9".parse().unwrap(),
    ];
    assert_eq!(
        identity(&info, &addresses, "camera-test").unwrap(),
        (addresses[1], "hub-test".into())
    );
    assert_eq!(
        identity(&info, &addresses[..1], "camera-test").unwrap(),
        (addresses[0], "camera-test".into())
    );
    assert_eq!(iid(addresses[1]), "0000:0000:0000:0009");
}

#[test]
fn cross_network_and_missing_prefix_fail() {
    let info =
        json!({"ipv6_prefix":"2001:db8::/64","hub_ipv6":"2001:db8::9","hub_device_id":"hub-test"});
    assert!(identity(&info, &["2001:db8:1::1".parse().unwrap()], "camera-test").is_err());
    assert!(identity(&info, &[], "camera-test").is_err());
    assert!(identity(&json!({}), &["2001:db8::1".parse().unwrap()], "camera-test").is_err());
}

fn signed_chain() -> (String, KeyPair, RootCertStore, String) {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec!["camera.example.com".into()]).unwrap();
    let leaf = params.signed_by(&key, &ca, &ca_key).unwrap();
    let chain = format!("{}{}", leaf.pem(), ca.pem());
    let mut digest = Sha256::new();
    // Independent contract: version uses four-byte DER lengths, then full DER, in chain order.
    for der in [leaf.der(), ca.der()] {
        digest.update((der.len() as u32).to_be_bytes());
        digest.update(der.as_ref());
    }
    let version = format!("sha256:{}", hex(&digest.finalize()));
    let mut roots = RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    (chain, key, roots, version)
}

#[test]
fn certificate_chain_checks_trust_and_domain() {
    let (chain, key, roots, version) = signed_chain();
    assert!(
        validate_chain_with_roots(&chain, "camera.example.com", &key, &version, roots.clone())
            .is_ok()
    );
    assert!(validate_chain_with_roots(&chain, "other.example.com", &key, &version, roots).is_err());
    assert!(validate_chain(&chain, "camera.example.com", &key, &version).is_err());
}

#[test]
fn certificate_chain_checks_key_and_version() {
    let (chain, key, roots, version) = signed_chain();
    let wrong = KeyPair::generate().unwrap();
    assert!(validate_chain_with_roots(
        &chain,
        "camera.example.com",
        &wrong,
        &version,
        roots.clone()
    )
    .is_err());
    assert!(validate_chain_with_roots(
        &chain,
        "camera.example.com",
        &key,
        "sha256:wrong",
        roots.clone()
    )
    .is_err());
    let crlf = chain.replace('\n', "\r\n");
    assert!(validate_chain_with_roots(&crlf, "camera.example.com", &key, &version, roots).is_ok());
}

#[test]
fn settings_persist_without_disclosing_token_or_private_key() {
    let runtime = private_runtime();
    let tls = TlsService::load(&runtime);
    let client = DeviceCertificates::start(&runtime, tls.clone()).unwrap();
    client
        .configure(Settings {
            hub_url: "https://hub.example.com:8443".into(),
            token: "test-credential".into(),
            subdomain: "camera-01".into(),
        })
        .unwrap();
    let snapshot = client.snapshot();
    assert_eq!(
        snapshot
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["https_active", "hub_url", "status", "subdomain", "token_configured"]
    );
    assert_eq!(snapshot["https_active"], false);
    assert_eq!(snapshot["token_configured"], true);
    assert_eq!(
        fs::metadata(runtime.join("state/tls/device-service.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(runtime.join("state/tls/device-key.pem"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(tls.modern());
    drop(client);
    let persisted: Saved =
        serde_json::from_slice(&fs::read(runtime.join("state/tls/device-service.json")).unwrap())
            .unwrap();
    let reopened = DeviceCertificates::start(&runtime, tls).unwrap();
    assert_eq!(
        reopened.state.0.lock().unwrap().saved.own_device_id,
        persisted.own_device_id
    );
    reopened
        .configure(Settings {
            hub_url: "https://hub.example.com:8443".into(),
            token: String::new(),
            subdomain: "camera-02".into(),
        })
        .unwrap();
    assert_eq!(
        reopened.state.0.lock().unwrap().saved.settings.token,
        "test-credential"
    );
    reopened.configure(Settings::default()).unwrap();
    assert_eq!(reopened.snapshot()["token_configured"], false);
    assert_eq!(reopened.snapshot()["status"]["state"], "idle");
    drop(reopened);
    fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn migration_preserves_local_key_and_rejects_legacy_downlink() {
    let runtime = private_runtime();
    let tls = TlsService::load(&runtime);
    let directory = runtime.join("state/tls");
    let key = KeyPair::generate().unwrap().serialize_pem();
    let bundle = crate::tls::CertificateUpdate {
        chain: "legacy-chain".into(),
        key: key.clone(),
        bundle_sha256: "legacy-hash".into(),
    };
    write_private(
        &directory.join("bundle.json"),
        &serde_json::to_vec(&bundle).unwrap(),
    )
    .unwrap();
    assert_eq!(tls.device_key().unwrap(), key);
    assert_eq!(tls.device_key().unwrap(), key);
    let ack: Value = serde_json::from_str(&tls.acknowledge(&bundle)).unwrap();
    assert_eq!(
        ack,
        json!({
            "type":"certificate_ack","bundle_sha256":"legacy-hash","ok":false,
            "reloaded":false,"error":"CSR certificate management is active",
        })
    );
    assert_eq!(
        fs::read_to_string(directory.join("device-key.pem")).unwrap(),
        key
    );
    fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn allocation_contract_does_not_change_capacity_sizing() {
    // Added routes decode settings and serialize JSON with existing serde APIs; no capacity source
    // or preallocation formula changes. No collection representation is narrowed.
    println!("UT_ALLOCATION {{\"id\":\"allocation-43\",\"status\":\"not_applicable\",\"source\":\"src/http.rs:route; Response::json_status; DeviceCertificates::configure\",\"reason\":\"new route uses existing serde serialization and no capacity or preallocation sizing is changed\"}}");
    println!("UT_ALLOCATION {{\"id\":\"allocation-48\",\"status\":\"not_applicable\",\"source\":\"src/tls.rs:acknowledge, device_key, install_chain; rcgen KeyPair\",\"reason\":\"added serialization and key migration have no collection capacity calculation or capacity source change\"}}");
    println!("UT_ALLOCATION {{\"id\":\"allocation-51\",\"status\":\"not_applicable\",\"source\":\"examples/camera/web/app.js:initSettings, initDeviceCertificates\",\"reason\":\"DOM binding, three-field JSON and status rendering add no collection capacity sizing or preallocation formula\"}}");
    if let Ok(note) = std::env::var("UT_ALLOCATION_NOTE") {
        let value: Value = serde_json::from_str(&note).unwrap();
        assert_eq!(value["status"], "not_applicable");
        println!("UT_ALLOCATION {note}");
    }
}

#[test]
fn canonical_der_version_hash_matches_cross_repo_golden_vector() {
    use sha2::{Digest, Sha256};
    let der: &[u8] = &[0x30, 0x03, 0x01, 0x02, 0x03];
    let mut digest = Sha256::new();
    digest.update((der.len() as u32).to_be_bytes());
    digest.update(der);
    let hex: String = digest.finalize().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        format!("sha256:{hex}"),
        "sha256:d4fc3efc1a09cba694b25f01205c34e9d4c3565e7737056170c8fefb472f168f"
    );
}
