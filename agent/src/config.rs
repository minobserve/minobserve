use std::{collections::BTreeMap, env, path::PathBuf, str::FromStr, time::Duration};

#[derive(Clone, Debug)]
pub struct Config {
    /// The server with its organization, such as `http://server:5080/api/default`.
    pub url: String,
    pub user: String,
    pub password: String,
    /// The certificates to trust in place of the public ones.
    pub ca_file: Option<PathBuf>,
    pub data_dir: PathBuf,
    /// How much may wait for the server. Beyond it, the agent stops reading until there is room.
    pub max_disk: u64,
    pub logs: Vec<String>,
    pub stream: String,
    pub interval: Duration,
    pub scrape: Vec<String>,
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

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let required = |name: &str| var(name).ok_or(format!("{name} has to be set"));
        let server = required("MINOBSERVE_URL")?;
        let org = var("MINOBSERVE_ORG").unwrap_or("default".into());
        let config = Self {
            url: format!("{}/api/{org}", server.trim_end_matches('/')),
            user: required("MINOBSERVE_USER")?,
            password: required("MINOBSERVE_PASSWORD")?,
            ca_file: var("MINOBSERVE_CA_FILE").map(PathBuf::from),
            data_dir: var("MINOBSERVE_DATA_DIR")
                .unwrap_or("./data/".into())
                .into(),
            max_disk: number::<u64>("MINOBSERVE_MAX_DISK_MB", 256)?.max(16) << 20,
            logs: list("MINOBSERVE_LOGS"),
            stream: var("MINOBSERVE_STREAM").unwrap_or("logs".into()),
            interval: Duration::from_secs(number("MINOBSERVE_INTERVAL", 5)?.max(1)),
            scrape: list("MINOBSERVE_SCRAPE"),
            scrape_interval: Duration::from_secs(number("MINOBSERVE_SCRAPE_INTERVAL", 60)?.max(1)),
            labels: labels("MINOBSERVE_LABELS")?,
        };
        if config.logs.is_empty() && config.scrape.is_empty() {
            return Err("MINOBSERVE_LOGS or MINOBSERVE_SCRAPE has to be set".into());
        }
        Ok(config)
    }
}
