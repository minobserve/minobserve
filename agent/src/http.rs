use std::{fs, io, time::Duration};

use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::Value;
use ureq::{
    Agent,
    http::StatusCode,
    tls::{Certificate, PemItem, RootCerts, TlsConfig, parse_pem},
};

use crate::{
    buffer::{Header, Kind},
    config::Config,
};

/// What a target may reply at most.
const MAX_REPLY: u64 = 32 << 20;

pub struct Client {
    agent: Agent,
    url: String,
    stream: String,
    login: String,
}

fn certificates(config: &Config) -> io::Result<RootCerts> {
    let Some(path) = &config.ca_file else {
        return Ok(RootCerts::WebPki);
    };
    let mut found: Vec<Certificate<'static>> = vec![];
    for item in parse_pem(&fs::read(path)?) {
        if let PemItem::Certificate(certificate) = item.map_err(io::Error::other)? {
            found.push(certificate);
        }
    }
    Ok(RootCerts::new_with_certs(&found))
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
        let tls = TlsConfig::builder().root_certs(certificates(config)?);
        let agent = Agent::config_builder()
            .tls_config(tls.build())
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(60)))
            .build();
        let login = format!("{}:{}", config.user, config.password);
        Ok(Self {
            agent: agent.into(),
            url: config.url.clone(),
            stream: config.stream.clone(),
            login: format!("Basic {}", BASE64_STANDARD.encode(login)),
        })
    }

    /// Returns without an error only if the server has said that it has saved the payload.
    pub fn send(&self, payload: &[u8]) -> Result<(), String> {
        let (header, body) = Header::parse(payload).ok_or("The payload has no header")?;
        let (path, encoding, content_type) = match header.kind {
            Kind::Logs => (format!("{}/_json", self.stream), "zstd", "application/json"),
            Kind::Metrics => {
                let path = "prometheus/api/v1/write".to_string();
                (path, "snappy", "application/x-protobuf")
            }
        };
        let request = self
            .agent
            .post(format!("{}/{path}", self.url))
            .header("Authorization", &self.login)
            .header("Content-Encoding", encoding)
            .header("Content-Type", content_type);
        let mut reply = request.send(body).map_err(|e| e.to_string())?;
        let status = reply.status();
        let text = reply
            .body_mut()
            .read_to_string()
            .map_err(|e| e.to_string())?;
        match is_saved(header.kind, status, &text) {
            true => Ok(()),
            false => {
                let text: String = text.chars().take(200).collect();
                Err(format!("status {status} {text}"))
            }
        }
    }

    pub fn scrape(&self, url: &str) -> Result<String, String> {
        let accept = "text/plain;version=0.0.4";
        let request = self.agent.get(url).header("Accept", accept);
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
}
