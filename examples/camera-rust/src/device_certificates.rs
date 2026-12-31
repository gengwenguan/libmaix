//! HTTPS CSR client. Certificate identity and credentials are private runtime state.
use crate::{
    netinfo,
    tls::{write_private, TlsService},
};
use anyhow::{bail, Context, Result};
use rcgen::{CertificateParams, DnType, KeyPair};
use reqwest::{blocking::Client, Url};
use rustls::{
    client::{danger::ServerCertVerifier, WebPkiServerVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
    RootCertStore,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    net::Ipv6Addr,
    path::Path,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Settings {
    pub hub_url: String,
    pub token: String,
    pub subdomain: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Registration {
    hub_url: String,
    device_id: String,
    domain: String,
    revision: Option<u64>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Saved {
    settings: Settings,
    own_device_id: String,
    registration: Registration,
    installed_domain: String,
    installed_version: Option<String>,
    last_installation: Option<Value>,
}

struct State {
    saved: Saved,
    generation: u64,
    status: Value,
    stop: bool,
}

pub struct DeviceCertificates {
    state: Arc<(Mutex<State>, Condvar)>,
    path: std::path::PathBuf,
    tls: Arc<TlsService>,
    worker: Option<JoinHandle<()>>,
}

impl DeviceCertificates {
    pub fn start(runtime: &Path, tls: Arc<TlsService>) -> Result<Self> {
        let path = runtime.join("state/tls/device-service.json");
        let mut saved: Saved = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(error) => return Err(error.into()),
        };
        if saved.own_device_id.is_empty() {
            let mut bytes = [0u8; 16];
            fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
            saved.own_device_id = format!("camera-{}", hex(&bytes));
            write_private(&path, &serde_json::to_vec(&saved)?)?;
        }
        // A configured client disables legacy downlink before any network request.
        if !saved.settings.hub_url.is_empty() {
            tls.device_key()?;
        }
        let state = Arc::new((
            Mutex::new(State {
                saved,
                generation: 0,
                status: json!({"state":"idle"}),
                stop: false,
            }),
            Condvar::new(),
        ));
        let worker_state = state.clone();
        let worker_path = path.clone();
        let worker_tls = tls.clone();
        let worker = thread::Builder::new()
            .name("camera-csr-sync".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                certificate_loop(worker_state, worker_path, worker_tls);
            })?;
        Ok(Self {
            state,
            path,
            tls,
            worker: Some(worker),
        })
    }

    pub fn snapshot(&self) -> Value {
        let state = self.state.0.lock().unwrap();
        json!({
            "hub_url":state.saved.settings.hub_url,
            "subdomain":state.saved.settings.subdomain,
            "token_configured":!state.saved.settings.token.is_empty(),
            "status":state.status,
            "https_active": self.tls.current().is_some(),
        })
    }

    pub fn configure(&self, mut settings: Settings) -> Result<()> {
        settings.hub_url = settings.hub_url.trim().trim_end_matches('/').into();
        settings.subdomain = settings.subdomain.trim().to_ascii_lowercase();
        let mut state = self.state.0.lock().unwrap();
        if settings.hub_url.is_empty() && settings.subdomain.is_empty() {
            settings.token.clear();
        } else {
            validate_hub_url(&settings.hub_url)?;
            validate_label(&settings.subdomain)?;
            if settings.token.is_empty() {
                settings.token = state.saved.settings.token.clone();
            }
            if settings.token.is_empty()
                || settings.token.len() > 1024
                || settings.token.bytes().any(|byte| byte <= 32 || byte >= 127)
            {
                bail!("invalid_token");
            }
            self.tls.device_key()?;
        }
        let mut saved = state.saved.clone();
        saved.settings = settings;
        write_private(&self.path, &serde_json::to_vec(&saved)?)?;
        state.saved = saved;
        state.generation += 1;
        state.status =
            json!({"state":if state.saved.settings.hub_url.is_empty() {"idle"} else {"pending"}});
        self.state.1.notify_one();
        Ok(())
    }
}

impl Drop for DeviceCertificates {
    fn drop(&mut self) {
        self.state.0.lock().unwrap().stop = true;
        self.state.1.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn certificate_loop(
    state: Arc<(Mutex<State>, Condvar)>,
    path: std::path::PathBuf,
    tls: Arc<TlsService>,
) {
    let mut client: Option<Result<Client, reqwest::Error>> = None;
    let mut next = Instant::now();
    let mut observed_generation = u64::MAX;
    let mut observed_addresses = Vec::new();
    let mut blocked_generation = None;
    loop {
        let guard = state.0.lock().unwrap();
        if guard.stop {
            return;
        }
        let saved = guard.saved.clone();
        let generation = guard.generation;
        if blocked_generation != Some(generation) {
            blocked_generation = None;
        }
        if saved.settings.hub_url.is_empty() || blocked_generation.is_some() {
            drop(state.1.wait(guard).unwrap());
            continue;
        }
        drop(guard);
        let addresses = netinfo::stable_addresses().unwrap_or_default();
        let changed = generation != observed_generation || addresses != observed_addresses;
        observed_generation = generation;
        observed_addresses = addresses.clone();
        if changed || Instant::now() >= next {
            let active_client = client.get_or_insert_with(|| {
                Client::builder()
                    .https_only(true)
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(Duration::from_secs(10))
                    .timeout(Duration::from_secs(20))
                    .build()
            });
            let result = active_client
                .as_ref()
                .map_err(|_| anyhow::anyhow!("https_client_failed"))
                .and_then(|client| synchronize(client, &saved, &addresses, &tls));
            let mut guard = state.0.lock().unwrap();
            if guard.generation == generation {
                match result {
                    Ok(mut outcome) => {
                        if let Some((version, chain, key)) = outcome.install.take() {
                            match tls.install_chain(&chain, &key) {
                                Ok(_) => {
                                    outcome.saved.installed_domain =
                                        outcome.saved.registration.domain.clone();
                                    outcome.saved.installed_version = Some(version.clone());
                                    outcome.saved.last_installation = Some(json!({
                                        "attempted_version":version, "ok":true, "error_code":null,
                                    }));
                                    outcome.retry = 1; // Report the actually installed version once.
                                    outcome.status["state"] = json!("installed");
                                }
                                Err(_) => {
                                    outcome.saved.last_installation = Some(json!({
                                        "attempted_version":version, "ok":false, "error_code":"tls_install_failed",
                                    }));
                                    outcome.retry = 60;
                                    outcome.status["state"] = json!("install_failed");
                                }
                            }
                        }
                        match write_private(&path, &serde_json::to_vec(&outcome.saved).unwrap()) {
                            Ok(_) => {
                                guard.saved = outcome.saved;
                                guard.status = outcome.status;
                            }
                            Err(_) => guard.status = json!({"state":"state_save_failed"}),
                        }
                        next = Instant::now() + Duration::from_secs(outcome.retry);
                    }
                    Err(error) => {
                        // Only locally chosen error codes reach UI/logs; never dump HTTP credentials.
                        let code = error.to_string();
                        if code == "hub_http_401" {
                            blocked_generation = Some(generation);
                            guard.status = json!({"state":"authorization_required","error":code});
                        } else {
                            guard.status = json!({"state":"error","error":code});
                        }
                        next = Instant::now() + Duration::from_secs(60);
                    }
                }
            }
        }
        let guard = state.0.lock().unwrap();
        if guard.stop {
            return;
        }
        let delay = next
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_secs(1), Duration::from_secs(30));
        let _ = state.1.wait_timeout(guard, delay).unwrap();
    }
}

struct Outcome {
    saved: Saved,
    status: Value,
    retry: u64,
    install: Option<(String, String, String)>,
}

fn csr(domain: &str, key: &KeyPair) -> Result<String> {
    let mut params = CertificateParams::new(vec![domain.to_owned()]).context("invalid_domain")?;
    params.distinguished_name.push(DnType::CommonName, domain);
    Ok(params.serialize_request(key)?.pem()?)
}

fn response_json(response: reqwest::blocking::Response) -> Result<Value> {
    let status = response.status();
    if !matches!(status.as_u16(), 200 | 202 | 409) {
        bail!("hub_http_{}", status.as_u16());
    }
    let mut bytes = Vec::new();
    response
        .take(128 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow::anyhow!("hub_read_failed"))?;
    if bytes.len() > 128 * 1024 {
        bail!("hub_response_too_large");
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid_hub_response"))
}

fn synchronize(
    client: &Client,
    saved: &Saved,
    addresses: &[Ipv6Addr],
    tls: &TlsService,
) -> Result<Outcome> {
    let settings = &saved.settings;
    if addresses.is_empty() {
        bail!("stable_ipv6_unavailable");
    }
    validate_hub_url(&settings.hub_url)?;
    let info = response_json(
        client
            .get(format!("{}/api/v1/device-services/info", settings.hub_url))
            .bearer_auth(&settings.token)
            .send()
            .map_err(|_| anyhow::anyhow!("hub_connection_failed"))?,
    )?;
    if info["protocol_version"].as_u64() != Some(1) {
        bail!("unsupported_protocol");
    }
    let base = info["base_domain"]
        .as_str()
        .context("invalid_base_domain")?
        .to_ascii_lowercase();
    let domain = full_domain(&settings.subdomain, &base)?;
    let (address, device_id) = identity(&info, addresses, &saved.own_device_id)?;
    let key_pem = tls.device_key()?;
    let key = KeyPair::from_pem(&key_pem).context("invalid_local_key")?;
    let csr = csr(&domain, &key)?;
    let mut updated = saved.clone();
    if updated.registration.hub_url != settings.hub_url
        || updated.registration.device_id != device_id
    {
        updated.registration = Registration {
            hub_url: settings.hub_url.clone(),
            device_id: device_id.clone(),
            domain: domain.clone(),
            revision: None,
        };
    }
    let installed_version = if saved.installed_domain == domain && tls.current().is_some() {
        saved.installed_version.clone()
    } else {
        None
    };
    let body = json!({
        "protocol_version":1, "device_id":device_id, "service_id":"camera",
        "domain":domain, "ipv6_iid":iid(address), "csr_pem":csr,
        "registration_revision":updated.registration.revision,
        "installed_version":installed_version, "last_installation":saved.last_installation,
    });
    let response = response_json(
        client
            .post(format!("{}/api/v1/device-services/sync", settings.hub_url))
            .bearer_auth(&settings.token)
            .json(&body)
            .send()
            .map_err(|_| anyhow::anyhow!("hub_connection_failed"))?,
    )?;
    if response["error"].as_str() == Some("revision_conflict") {
        // Refresh the server revision; the next attempt reads the actual local address again.
        updated.registration.revision = Some(
            response["registration_revision"]
                .as_u64()
                .context("invalid_revision")?,
        );
        return Ok(Outcome {
            saved: updated,
            retry: 30,
            install: None,
            status: json!({"state":"pending","domain":domain,"base_domain":base,"error":"revision_refreshed"}),
        });
    }
    if response["error"].is_string() {
        bail!("hub_http_409");
    }
    if response["protocol_version"].as_u64() != Some(1)
        || response["domain"].as_str() != Some(domain.as_str())
    {
        bail!("invalid_hub_response");
    }
    updated.registration.domain = domain.clone();
    updated.registration.revision = Some(
        response["registration_revision"]
            .as_u64()
            .context("invalid_revision")?,
    );
    let cert = &response["certificate"];
    let mut install = None;
    let mut status = json!({"state":"pending","base_domain":base,"domain":domain,"ipv6":address.to_string(),"dns":response["dns"],"certificate":cert["state"],
        "management_error":response["management"]["error"].as_str().or_else(|| cert["error"].as_str()),
        "retry_at_epoch":response["management"]["retry_at_epoch"],
    });
    let mut retry = response["retry_after_seconds"]
        .as_u64()
        .unwrap_or(60)
        .clamp(30, 86_400);
    if cert["state"].as_str() == Some("ready") {
        let version = cert["version"]
            .as_str()
            .context("invalid_certificate_version")?;
        if cert["changed"].as_bool() == Some(true) {
            let chain = cert["chain_pem"]
                .as_str()
                .context("missing_certificate_chain")?;
            match validate_chain(chain, &domain, &key, version) {
                Ok(_) => install = Some((version.into(), chain.into(), key_pem)),
                Err(_) => {
                    updated.last_installation = Some(json!({
                        "attempted_version":version, "ok":false, "error_code":"certificate_validation_failed",
                    }));
                    status["state"] = json!("certificate_validation_failed");
                    retry = 60;
                }
            }
        } else if installed_version.as_deref() == Some(version) && tls.current().is_some() {
            status["state"] = json!("ready");
        } else {
            // The live context may have failed to load after a restart: request the chain again.
            updated.installed_version = None;
            retry = 30;
        }
    }
    Ok(Outcome {
        saved: updated,
        status,
        retry,
        install,
    })
}

pub(crate) fn validate_hub_url(value: &str) -> Result<()> {
    let url = Url::parse(value).context("invalid_hub_url")?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        bail!("invalid_hub_url");
    }
    Ok(())
}
fn validate_label(label: &str) -> Result<()> {
    if label.is_empty()
        || label.len() > 63
        || label.starts_with('-')
        || label.ends_with('-')
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        bail!("invalid_subdomain");
    }
    Ok(())
}
pub(crate) fn full_domain(label: &str, base: &str) -> Result<String> {
    validate_label(label)?;
    if base.len() > 189 || !base.contains('.') {
        bail!("invalid_base_domain");
    }
    for part in base.split('.') {
        validate_label(part).context("invalid_base_domain")?;
    }
    Ok(format!("{label}.{base}"))
}
pub(crate) fn identity(
    info: &Value,
    addresses: &[Ipv6Addr],
    own: &str,
) -> Result<(Ipv6Addr, String)> {
    let prefix = info["ipv6_prefix"]
        .as_str()
        .context("hub_network_unavailable")?
        .strip_suffix("/64")
        .context("unsupported_prefix")?
        .parse::<Ipv6Addr>()
        .context("invalid_prefix")?;
    if prefix.segments()[0] & 0xe000 != 0x2000 {
        bail!("invalid_prefix");
    }
    let hub = info["hub_ipv6"]
        .as_str()
        .and_then(|value| value.parse::<Ipv6Addr>().ok());
    let address = hub
        .filter(|value| addresses.contains(value))
        .or_else(|| {
            addresses
                .iter()
                .copied()
                .find(|value| u128::from(*value) >> 64 == u128::from(prefix) >> 64)
        })
        .context("same_network_stable_ipv6_required")?;
    if u128::from(address) >> 64 != u128::from(prefix) >> 64 {
        bail!("same_network_stable_ipv6_required");
    }
    let device = if Some(address) == hub {
        info["hub_device_id"]
            .as_str()
            .context("invalid_hub_identity")?
    } else {
        own
    };
    if device.is_empty()
        || device.len() > 96
        || !device
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        bail!("invalid_hub_identity");
    }
    Ok((address, device.into()))
}
fn iid(address: Ipv6Addr) -> String {
    let s = address.segments();
    format!("{:04x}:{:04x}:{:04x}:{:04x}", s[4], s[5], s[6], s[7])
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn validate_chain(
    chain: &str,
    domain: &str,
    key: &KeyPair,
    version: &str,
) -> Result<()> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    validate_chain_with_roots(chain, domain, key, version, roots)
}

fn validate_chain_with_roots(
    chain: &str,
    domain: &str,
    key: &KeyPair,
    version: &str,
    roots: RootCertStore,
) -> Result<()> {
    if chain.len() > 64 * 1024 {
        bail!("invalid_chain");
    }
    let pems = x509_parser::pem::Pem::iter_from_buffer(chain.as_bytes())
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("invalid_chain")?;
    if pems.is_empty() || pems.iter().any(|pem| pem.label != "CERTIFICATE") {
        bail!("invalid_chain");
    }
    let leaf = pems[0].parse_x509().context("invalid_chain")?;
    if leaf.public_key().raw != key.public_key_der() {
        bail!("certificate_key_mismatch");
    }
    let mut digest = Sha256::new();
    for pem in &pems {
        digest.update((pem.contents.len() as u32).to_be_bytes());
        digest.update(&pem.contents);
    }
    if format!("sha256:{}", hex(&digest.finalize())) != version {
        bail!("certificate_version_mismatch");
    }
    let verifier = WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::new(rustls::crypto::ring::default_provider()),
    )
    .build()?;
    let certificates: Vec<_> = pems
        .iter()
        .map(|pem| CertificateDer::from(pem.contents.as_slice()))
        .collect();
    let now = UnixTime::since_unix_epoch(SystemTime::now().duration_since(UNIX_EPOCH)?);
    verifier.verify_server_cert(
        &certificates[0],
        &certificates[1..],
        &ServerName::try_from(domain)?,
        &[],
        now,
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "device_certificates_tests.rs"]
mod tests;
