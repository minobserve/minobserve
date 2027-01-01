use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use base64::{Engine, prelude::BASE64_STANDARD};
use rustls::{
    crypto::aws_lc_rs::default_provider,
    pki_types::{CertificateDer, PrivateKeyDer},
    sign::CertifiedKey,
};
use serde_json::Value;
use ureq::{
    Agent,
    http::StatusCode,
    tls::{Certificate, ClientCert, PemItem, PrivateKey, RootCerts, TlsConfig, parse_pem},
};

use crate::{buffer::Kind, config::Config};

/// How long the server may take: it gives up a second per 16 KB after the first minute, and then
/// there is still time for its reply.
const TIMEOUT: Duration = Duration::from_secs(90);
const MIN_SPEED: usize = 16 << 10;
/// What fails only after this time may work in smaller parts.
const SLOW: Duration = Duration::from_secs(50);
const MIN_PART: usize = 64 << 10;

/// What a target may reply at most.
const MAX_REPLY: u64 = 32 << 20;

/// What changes with a file.
type Version = Option<(SystemTime, u64, u64)>;

struct Sender {
    /// Those of the files with certificates, from before they were read.
    versions: Vec<Version>,
    agent: Agent,
}

pub struct Client {
    config: Config,
    sender: Mutex<Sender>,
    /// Without the client certificate, which is not for the targets.
    scraper: Agent,
    login: Option<String>,
}

fn version(path: &PathBuf) -> Version {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len(), metadata.ino()))
}

fn versions(config: &Config) -> Vec<Version> {
    let pair = config
        .client_cert
        .iter()
        .flat_map(|(cert, key)| [cert, key]);
    config.ca_file.iter().chain(pair).map(version).collect()
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    fs::read(path).map_err(|e| io::Error::other(format!("{}: {e}", path.display())))
}

fn certificates(path: &Path) -> io::Result<Vec<Certificate<'static>>> {
    let mut found = vec![];
    for item in parse_pem(&read(path)?) {
        if let PemItem::Certificate(certificate) = item.map_err(io::Error::other)? {
            found.push(certificate);
        }
    }
    match found.is_empty() {
        true => Err(io::Error::other(format!(
            "{} has no certificate",
            path.display()
        ))),
        false => Ok(found),
    }
}

fn client_cert(cert: &Path, key: &Path) -> io::Result<ClientCert> {
    let chain = certificates(cert)?;
    let invalid = |e: String| io::Error::other(format!("{}: {e}", key.display()));
    let key = PrivateKey::from_pem(&read(key)?).map_err(|e| invalid(e.to_string()))?;
    // ureq panics if they do not belong together, as between the writes of two new files
    let der = chain.iter().map(|c| CertificateDer::from(c.der().to_vec()));
    PrivateKeyDer::try_from(key.der())
        .map_err(|e| invalid(e.to_string()))
        .and_then(|key| {
            CertifiedKey::from_der(der.collect(), key.clone_key(), &default_provider())
                .map_err(|e| invalid(e.to_string()))
        })?;
    Ok(ClientCert::new_with_certs(&chain, key))
}

fn agent(config: &Config, is_sender: bool) -> io::Result<Agent> {
    let roots = match &config.ca_file {
        Some(path) => RootCerts::new_with_certs(&certificates(path)?),
        None => RootCerts::WebPki,
    };
    let pair = config.client_cert.as_ref().filter(|_| is_sender);
    let pair = pair.map(|(cert, key)| client_cert(cert, key)).transpose()?;
    let tls = TlsConfig::builder().root_certs(roots).client_cert(pair);
    let agent = Agent::config_builder()
        .tls_config(tls.build())
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(60)))
        .build();
    Ok(agent.into())
}

/// Something on the way, such as the login page of a network, may also reply with a success.
fn is_saved(kind: Kind, status: StatusCode, body: &str) -> bool {
    match kind {
        Kind::Metrics => status == StatusCode::NO_CONTENT,
        Kind::Logs => {
            let reply: Option<Value> = serde_json::from_str(body).ok();
            status == StatusCode::OK && reply.is_some_and(|reply| reply["code"] == 200)
        }
    }
}

impl Client {
    pub fn new(config: &Config) -> io::Result<Self> {
        let login = config.login.as_ref();
        let login = login.map(|(user, password)| format!("{user}:{password}"));
        Ok(Self {
            config: config.clone(),
            sender: Mutex::new(Sender {
                versions: versions(config),
                agent: agent(config, true)?,
            }),
            scraper: agent(config, false)?,
            login: login.map(|login| format!("Basic {}", BASE64_STANDARD.encode(login))),
        })
    }

    /// Uses the certificates as they are now. While they are not valid, the last valid ones count.
    fn sender(&self) -> Agent {
        let mut sender = self.sender.lock().expect("no thread panics with this");
        let versions = versions(&self.config);
        if versions != sender.versions {
            sender.versions = versions;
            match agent(&self.config, true) {
                Ok(agent) => {
                    println!("The certificates have been read again");
                    sender.agent = agent;
                }
                Err(error) => eprintln!("The certificates stay as they were: {error}"),
            }
        }
        sender.agent.clone()
    }

    /// Returns without an error only if the server has said that it has saved the body.
    pub fn send(&self, kind: Kind, body: &[u8]) -> Result<(), Failure> {
        let (path, encoding, content_type) = match kind {
            Kind::Logs => (
                format!("{}/_json", self.config.stream),
                "zstd",
                "application/json",
            ),
            Kind::Metrics => {
                let path = "prometheus/api/v1/write".to_string();
                (path, "snappy", "application/x-protobuf")
            }
        };
        let mut request = self
            .sender()
            .post(format!("{}/{path}", self.config.url))
            .header("Content-Encoding", encoding)
            .header("Content-Type", content_type);
        if let Some(login) = &self.login {
            request = request.header("Authorization", login);
        }
        let start = Instant::now();
        let later = |e: ureq::Error| failure_after(start.elapsed(), body.len(), e.to_string());
        let timeout = TIMEOUT + Duration::from_secs((body.len() / MIN_SPEED) as u64);
        let request = request.config().timeout_global(Some(timeout)).build();
        let mut reply = request.send(body).map_err(later)?;
        let status = reply.status();
        let text = reply.body_mut().read_to_string().map_err(later)?;
        match is_saved(kind, status, &text) {
            true => Ok(()),
            false => Err(match failure(status, &text) {
                Failure::Later(message) => failure_after(start.elapsed(), body.len(), message),
                failure => failure,
            }),
        }
    }

    pub fn scrape(&self, url: &str) -> Result<String, String> {
        let accept = "text/plain;version=0.0.4";
        let request = self.scraper.get(url).header("Accept", accept);
        let timeout = Some(Duration::from_secs(10));
        let request = request.config().timeout_global(timeout).build();
        let mut reply = request.call().map_err(|e| e.to_string())?;
        if reply.status() != StatusCode::OK {
            return Err(format!("status {}", reply.status()));
        }
        let body = reply
            .body_mut()
            .with_config()
            .limit(MAX_REPLY)
            .lossy_utf8(true);
        body.read_to_string().map_err(|e| e.to_string())
    }
}

/// Why a body is not saved.
#[derive(Debug, PartialEq)]
pub enum Failure {
    /// The same request may work later.
    Later(String),
    /// Smaller requests may work.
    TooLarge {
        message: String,
        /// Or by something on the way, such as a proxy.
        by_server: bool,
    },
    /// The server will never take this body.
    Invalid(String),
}

/// On a slow link a large request never arrives in time, however often it is sent.
fn failure_after(time: Duration, size: usize, message: String) -> Failure {
    match time > SLOW && size > MIN_PART {
        true => Failure::TooLarge {
            message,
            by_server: false,
        },
        false => Failure::Later(message),
    }
}

fn failure(status: StatusCode, body: &str) -> Failure {
    let start: String = body.chars().take(200).collect();
    let message = format!("status {status} {start}");
    let reply: Option<Value> = serde_json::from_str(body).ok();
    let by_server = reply.is_some_and(|reply| reply["code"] == status.as_u16());
    match status {
        StatusCode::PAYLOAD_TOO_LARGE => Failure::TooLarge { message, by_server },
        StatusCode::BAD_REQUEST if by_server => Failure::Invalid(message),
        _ => Failure::Later(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_reply_of_the_server_counts() {
        let saved = r#"{"code":200,"status":[]}"#;
        assert!(is_saved(Kind::Logs, StatusCode::OK, saved));
        assert!(is_saved(Kind::Metrics, StatusCode::NO_CONTENT, ""));
        assert!(!is_saved(
            Kind::Logs,
            StatusCode::OK,
            "<html>Please log in</html>"
        ));
        assert!(!is_saved(
            Kind::Metrics,
            StatusCode::OK,
            "<html>Please log in</html>"
        ));
        assert!(!is_saved(
            Kind::Logs,
            StatusCode::SERVICE_UNAVAILABLE,
            saved
        ));
    }

    #[test]
    fn large_requests_become_smaller_on_a_slow_link() {
        let is_split = |seconds, size| {
            let failure = failure_after(Duration::from_secs(seconds), size, String::new());
            matches!(
                failure,
                Failure::TooLarge {
                    by_server: false,
                    ..
                }
            )
        };
        assert!(is_split(100, 1 << 20));
        assert!(!is_split(1, 1 << 20) && !is_split(100, 1000));
    }

    #[test]
    fn only_the_server_can_refuse_for_good() {
        let is_later = |status, body: &str| matches!(failure(status, body), Failure::Later(_));
        let invalid = r#"{"code":400,"message":"no"}"#;
        assert!(!is_later(StatusCode::BAD_REQUEST, invalid));
        for body in ["", "<html>Please log in</html>", r#"{"error":"x"}"#] {
            assert!(is_later(StatusCode::BAD_REQUEST, body), "{body}");
        }
        for status in [401, 403, 404, 408, 429, 500, 503] {
            let body = format!(r#"{{"code":{status}}}"#);
            assert!(is_later(StatusCode::from_u16(status).unwrap(), &body));
        }
        for (body, expected) in [(r#"{"code":413}"#, true), ("<html>", false)] {
            let failure = failure(StatusCode::PAYLOAD_TOO_LARGE, body);
            assert!(
                matches!(failure, Failure::TooLarge { by_server, .. } if by_server == expected)
            );
        }
    }
}
