use std::{collections::BTreeMap, env, path::PathBuf, str::FromStr, time::Duration};

use ureq::http::Uri;

#[derive(Clone, Debug)]
pub struct Config {
    /// The server with its organization, such as `http://server:5080/api/default`.
    pub url: String,
    /// Name and password, which a client certificate can replace.
    pub login: Option<(String, String)>,
    /// The certificates to trust in place of the public ones.
    pub ca_file: Option<PathBuf>,
    /// The certificate of the agent and its key.
    pub client_cert: Option<(PathBuf, PathBuf)>,
    pub data_dir: PathBuf,
    /// How much may wait for the server. Beyond it, the agent stops reading until there is room.
    pub max_disk: u64,
    pub logs: Vec<String>,
    /// The root of the machine, if its systemd journal is wanted.
    pub journal: Option<PathBuf>,
    pub stream: String,
    pub interval: Duration,
    pub scrape: Vec<String>,
    /// Where the files of the machine are, if its own metrics are wanted.
    pub system: Option<PathBuf>,
    pub scrape_interval: Duration,
    /// What each record and metric gets in addition.
    pub labels: BTreeMap<String, String>,
}

fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn number<T: FromStr>(name: &str, default: T) -> Result<T, String> {
    match var(name) {
        Some(value) => value
            .parse()
            .map_err(|_| format!("{name}={value} is not a number")),
        None => Ok(default),
    }
}

fn list(name: &str) -> Vec<String> {
    let value = var(name).unwrap_or_default();
    let parts = value.split(',').map(str::trim);
    parts.filter(|p| !p.is_empty()).map(String::from).collect()
}

fn labels(name: &str) -> Result<BTreeMap<String, String>, String> {
    let parse = |label: String| {
        let (key, value) = label.split_once('=')?;
        let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
        (!key.is_empty() && key.chars().all(is_name)).then(|| (key.to_string(), value.to_string()))
    };
    let labels: Option<_> = list(name).into_iter().map(parse).collect();
    labels.ok_or(format!("{name} has to be like node=a,site=b"))
}

/// Two settings that make sense only together.
fn pair(first: &str, second: &str) -> Result<Option<(String, String)>, String> {
    match (var(first), var(second)) {
        (Some(a), Some(b)) => Ok(Some((a, b))),
        (None, None) => Ok(None),
        _ => Err(format!("{first} and {second} have to be set together")),
    }
}

/// Reads it like the HTTP client, which could otherwise fail only later, and then forever.
fn is_address(url: &str) -> bool {
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    let (Some(host), Some(authority)) = (uri.host(), uri.authority()) else {
        return false;
    };
    let authority = authority.as_str();
    let address = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    // the library ignores a port that is no number
    let has_port = address != host;
    matches!(uri.scheme_str(), Some("http" | "https"))
        && !host.is_empty()
        && (!has_port || uri.port_u16().is_some())
}

/// What the address has as one part of its path. Otherwise the records would go elsewhere.
fn is_path_part(name: &str) -> bool {
    !name.contains(['/', '?', '#', '%']) && !matches!(name, "." | "..")
}

/// The address for messages, which others can read, without a login or a query that may be secret.
pub fn public_url(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    // also if the login has a slash, which makes the address invalid
    let rest = rest.rsplit_once('@').map_or(rest, |(_, rest)| rest);
    match scheme {
        "" => rest.to_string(),
        _ => format!("{scheme}://{rest}"),
    }
}

/// The host and port of a valid address.
pub fn host(url: &str) -> String {
    let uri = url.parse::<Uri>().ok();
    let authority = uri.as_ref().and_then(Uri::authority);
    let authority = authority.map_or("", |authority| authority.as_str());
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    host.to_string()
}

fn check_url(name: &str, url: &str) -> Result<(), String> {
    is_address(url).then_some(()).ok_or(format!(
        "{name}={} has to be an address like https://example.com:5080",
        public_url(url)
    ))
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let required = |name: &str| var(name).ok_or(format!("{name} has to be set"));
        let server = required("MINOBSERVE_URL")?;
        let org = var("MINOBSERVE_ORG").unwrap_or("default".into());
        check_url("MINOBSERVE_URL", &server)?;
        if server.contains(['?', '#']) {
            return Err("MINOBSERVE_URL cannot have a ? or #".into());
        }
        let config = Self {
            url: format!("{}/api/{org}", server.trim_end_matches('/')),
            login: pair("MINOBSERVE_USER", "MINOBSERVE_PASSWORD")?,
            ca_file: var("MINOBSERVE_CA_FILE").map(PathBuf::from),
            client_cert: pair("MINOBSERVE_CERT_FILE", "MINOBSERVE_KEY_FILE")?
                .map(|(cert, key)| (cert.into(), key.into())),
            data_dir: var("MINOBSERVE_DATA_DIR")
                .unwrap_or("./data/".into())
                .into(),
            max_disk: number::<u64>("MINOBSERVE_MAX_DISK_MB", 256)?.max(16) << 20,
            logs: list("MINOBSERVE_LOGS"),
            journal: var("MINOBSERVE_JOURNAL").map(PathBuf::from),
            stream: var("MINOBSERVE_STREAM").unwrap_or("logs".into()),
            interval: Duration::from_secs(number("MINOBSERVE_INTERVAL", 5)?.max(1)),
            scrape: list("MINOBSERVE_SCRAPE"),
            system: var("MINOBSERVE_SYSTEM").map(PathBuf::from),
            scrape_interval: Duration::from_secs(number("MINOBSERVE_SCRAPE_INTERVAL", 60)?.max(1)),
            labels: labels("MINOBSERVE_LABELS")?,
        };
        for (name, part) in [("ORG", &org), ("STREAM", &config.stream)] {
            if !is_path_part(part) {
                return Err(format!(
                    "MINOBSERVE_{name}={part} cannot have any of / ? # %"
                ));
            }
        }
        let address = format!("{}/{}/_json", config.url, config.stream);
        if !is_address(&address) {
            let names = "MINOBSERVE_URL, _ORG and _STREAM";
            let address = public_url(&address);
            return Err(format!("{names} give no valid address: {address}"));
        }
        for target in &config.scrape {
            check_url("MINOBSERVE_SCRAPE", target)?;
        }
        for pattern in &config.logs {
            glob::Pattern::new(pattern)
                .map_err(|e| format!("MINOBSERVE_LOGS={pattern} is not valid: {e}"))?;
        }
        if config.login.is_none() && config.client_cert.is_none() {
            return Err("MINOBSERVE_USER or MINOBSERVE_CERT_FILE has to be set".into());
        }
        if config.client_cert.is_some() && !config.url.starts_with("https://") {
            return Err("MINOBSERVE_CERT_FILE needs a MINOBSERVE_URL with https".into());
        }
        if let Some(root) = &config.system
            && !root.join("proc/stat").exists()
        {
            return Err("MINOBSERVE_SYSTEM has to be the root of the machine, such as /".into());
        }
        let has_files = !config.logs.is_empty() || config.journal.is_some();
        if !has_files && config.scrape.is_empty() && config.system.is_none() {
            let names = "MINOBSERVE_LOGS, _JOURNAL, _SCRAPE or _SYSTEM";
            return Err(format!("{names} has to be set"));
        }
        Ok(config)
    }
}

#[cfg(test)]
impl Config {
    pub fn for_test(url: String) -> Self {
        Self {
            url,
            login: None,
            ca_file: None,
            client_cert: None,
            data_dir: PathBuf::new(),
            max_disk: 16 << 20,
            logs: vec![],
            journal: None,
            stream: "logs".into(),
            interval: Duration::ZERO,
            scrape: vec![],
            system: None,
            scrape_interval: Duration::ZERO,
            labels: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_have_no_passwords() {
        for (url, public, name) in [
            ("http://a:80/m", "http://a:80/m", "a:80"),
            ("http://u:secret@a:80/m?key=secret", "http://a:80/m", "a:80"),
            (
                "https://u:se@cret@[::1]/m/x#secret",
                "https://[::1]/m/x",
                "",
            ),
            ("http://u:se/cret@a/m", "http://a/m", ""),
            ("u:secret@a", "a", ""),
            ("http://a/m?url=http://u:secret@b", "http://a/m", "a"),
        ] {
            assert_eq!(public_url(url), public);
            if !name.is_empty() {
                assert_eq!(host(url), name);
            }
        }
        let error = check_url("X", "http://u:secret@a:x").unwrap_err();
        assert!(
            !error.contains("secret") && error.contains("X=http://a:x"),
            "{error}"
        );
    }

    #[test]
    fn only_addresses_of_servers_are_urls() {
        for url in [
            "http://a",
            "https://example.com:5080/x",
            "http://10.0.0.1:5080",
            "http://[::1]:5080",
            "http://[::1]",
            "http://logs:logs@logs:5080",
            "http://a/metrics?format=text",
        ] {
            assert!(is_address(url), "{url}");
        }
        for url in [
            "example.com",
            "example.com:5080",
            "ftp://a",
            "https://",
            "https:///logs",
            "http://:5080",
            "https://example .com",
            "http://a:b",
            "http://logs:logs",
            "http://logs:logs@logs:logs",
            "http://[::1]:x",
        ] {
            assert!(!is_address(url), "{url}");
        }
        for name in ["default", "My.App", "app-1_x"] {
            assert!(is_path_part(name), "{name}");
        }
        for name in ["a/b", "a?b", "a#b", "a%2Fb", "..", "."] {
            assert!(!is_path_part(name), "{name}");
        }
    }
}
