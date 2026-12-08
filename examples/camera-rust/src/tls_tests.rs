use super::*;
use rcgen::{CertificateParams, KeyPair};

#[test]
fn certificate_validity_has_exact_expiry_boundary() {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(vec!["camera.example.com".into()]).unwrap();
    params.not_before = rcgen::date_time_ymd(2026, 1, 1);
    params.not_after = rcgen::date_time_ymd(2027, 1, 1);
    let chain = params.self_signed(&key).unwrap().pem();
    let start = 1767225600;
    let end = 1798761600;
    assert_eq!(certificate_expiry(&chain, start).unwrap(), end);
    assert_eq!(certificate_expiry(&chain, end - 1).unwrap(), end);
    assert!(certificate_expiry(&chain, start - 1).is_err());
    assert!(certificate_expiry(&chain, end).is_err());
    assert!(certificate_expiry("invalid PEM", start).is_err());
}

#[test]
fn expired_cache_is_rejected_without_replacing_device_key() {
    let directory = std::env::temp_dir().join(format!("camera-expired-{}", epoch_seconds()));
    fs::create_dir_all(directory.join("state/tls")).unwrap();
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(vec!["camera.example.com".into()]).unwrap();
    params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    params.not_after = rcgen::date_time_ymd(2021, 1, 1);
    let chain = params.self_signed(&key).unwrap().pem();
    let bundle = CertificateUpdate {
        bundle_sha256: bundle_hash(&chain, &key.serialize_pem()),
        chain,
        key: key.serialize_pem(),
    };
    write_private(
        &directory.join("state/tls/bundle.json"),
        &serde_json::to_vec(&bundle).unwrap(),
    )
    .unwrap();
    write_private(
        &directory.join("state/tls/device-key.pem"),
        bundle.key.as_bytes(),
    )
    .unwrap();
    let before = fs::read(directory.join("state/tls/bundle.json")).unwrap();
    let service = TlsService::load(&directory);
    assert!(service.current().is_none());
    assert_eq!(service.device_key().unwrap(), bundle.key);
    assert_eq!(
        fs::read(directory.join("state/tls/bundle.json")).unwrap(),
        before
    );
    fs::remove_dir_all(directory).unwrap();
}
