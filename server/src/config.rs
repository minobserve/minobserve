// Copyright 2026 OpenObserve Inc.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

use std::{env, num::NonZeroUsize, path::PathBuf, str::FromStr, time::Duration};

use axum::http::HeaderName;

use crate::{
    logins::{is_example, problem_of},
    remote::Remote,
};

const MB: u64 = 1 << 20;

/// The name in the login of a gateway.
pub const GATEWAY: &str = "gateway";

/// Something in front of the server that knows the cluster of a request, such as from the
/// certificate of the client.
#[derive(Clone, Debug)]
pub struct Gateway {
    pub password: String,
    /// The header with the name of the cluster, which counts only with the password.
    pub header: HeaderName,
}

const MAX_CONNECTIONS: NonZeroUsize = NonZeroUsize::new(1024).unwrap();

#[derive(Clone, Debug)]
pub struct Config {
    pub addr: String,
    pub data_dir: PathBuf,
    pub user: String,
    pub password: String,
    /// A file with the logins of the clusters that can only write.
    pub clusters_file: Option<PathBuf>,
    /// The same logins without a file.
    pub clusters: Option<String>,
    pub gateway: Option<Gateway>,
    /// Where a proxy in front of the server puts the address of the client.
    pub client_ip_header: Option<HeaderName>,
    pub max_connections: NonZeroUsize,
    /// How long a write waits for others to share its fsync.
    pub sync_delay: Duration,
    /// How much may be only in memory and the log before it is written to files.
    pub memory_limit: usize,
    pub flush_interval: Duration,
    /// None for most of the space that is free at the first start.
    pub max_disk: Option<u64>,
    pub max_age: Option<Duration>,
    /// How many bytes of records each cluster can write per day.
    pub cluster_quota: Option<u64>,
    /// Where on S3 all records go, so that the local disk needs only the newest.
    pub remote: Option<Remote>,
    /// Whether a write waits for S3, so that the local disk need not last.
    pub log_on_s3: bool,
}

fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn number<T: FromStr>(name: &str, default: T) -> Result<T, String> {
    match var(name) {
        Some(value) => value
            .parse()
            .map_err(|_| format!("{name}={value} is not a valid number")),
        None => Ok(default),
    }
}

fn gateway(user: &str) -> Result<Option<Gateway>, String> {
    let name = var("MINOBSERVE_CLUSTER_HEADER");
    let Some(password) = var("MINOBSERVE_GATEWAY_PASSWORD") else {
        return match name {
            Some(_) => Err("MINOBSERVE_CLUSTER_HEADER needs MINOBSERVE_GATEWAY_PASSWORD".into()),
            None => Ok(None),
        };
    };
    if let Some(problem) = problem_of(&password) {
        return Err(format!("MINOBSERVE_GATEWAY_PASSWORD: {problem}"));
    }
    if user == GATEWAY {
        return Err(format!(
            "MINOBSERVE_USER cannot be {GATEWAY}, the name of the gateway"
        ));
    }
    let name = name.unwrap_or("x-mo-cluster".into());
    let header = name
        .parse()
        .map_err(|_| format!("MINOBSERVE_CLUSTER_HEADER={name} is not the name of a header"))?;
    Ok(Some(Gateway { password, header }))
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let required = |name: &str| var(name).ok_or(format!("{name} has to be set"));
        let quota: u64 = number("MINOBSERVE_CLUSTER_MB_PER_DAY", 0)?;
        let days: u64 = number("MINOBSERVE_MAX_AGE_DAYS", 0)?;
        let remote = match var("MINOBSERVE_S3_URI") {
            Some(uri) => {
                Some(Remote::from_env(&uri).map_err(|e| format!("MINOBSERVE_S3_URI: {e}"))?)
            }
            None => None,
        };
        let log_on_s3 = number("MINOBSERVE_S3_LOG", 0u8)? > 0;
        if log_on_s3 && remote.is_none() {
            return Err("MINOBSERVE_S3_LOG needs MINOBSERVE_S3_URI".to_string());
        }
        // each write to S3 costs money
        let sync_delay = if log_on_s3 { 1000 } else { 50 };
        let max_disk: u64 = number("MINOBSERVE_MAX_DISK_MB", 0)?;
        let user = required("MINOBSERVE_USER")?;
        let password = required("MINOBSERVE_PASSWORD")?;
        if is_example(&password) {
            return Err("MINOBSERVE_PASSWORD is that of the example".into());
        }
        let client_ip_header = var("MINOBSERVE_CLIENT_IP_HEADER").map(|name| {
            let header = name.parse();
            header.map_err(|_| format!("MINOBSERVE_CLIENT_IP_HEADER={name} is not a header"))
        });
        if var("MINOBSERVE_CLUSTERS").is_some() && var("MINOBSERVE_CLUSTERS_FILE").is_some() {
            return Err("Only one of MINOBSERVE_CLUSTERS and _CLUSTERS_FILE can be set".into());
        }
        Ok(Self {
            addr: format!(
                "{}:{}",
                var("MINOBSERVE_ADDR").unwrap_or("0.0.0.0".into()),
                number::<u16>("MINOBSERVE_PORT", 5080)?
            ),
            data_dir: var("MINOBSERVE_DATA_DIR")
                .unwrap_or("./data/".into())
                .into(),
            gateway: gateway(&user)?,
            client_ip_header: client_ip_header.transpose()?,
            max_connections: number::<NonZeroUsize>("MINOBSERVE_MAX_CONNECTIONS", MAX_CONNECTIONS)?,
            user,
            password,
            clusters_file: var("MINOBSERVE_CLUSTERS_FILE").map(PathBuf::from),
            clusters: var("MINOBSERVE_CLUSTERS"),
            sync_delay: Duration::from_millis(number("MINOBSERVE_SYNC_DELAY_MS", sync_delay)?),
            memory_limit: (number::<u64>("MINOBSERVE_MEMORY_MB", 4)?.max(1) * MB) as usize,
            flush_interval: Duration::from_secs(number("MINOBSERVE_FLUSH_SECONDS", 600)?),
            max_disk: (max_disk > 0).then_some(max_disk * MB),
            cluster_quota: (quota > 0).then_some(quota * MB),
            max_age: (days > 0).then_some(Duration::from_secs(days * 86_400)),
            remote,
            log_on_s3,
        })
    }
}

#[cfg(test)]
impl Config {
    pub fn for_test(dir: &std::path::Path) -> Self {
        Self {
            addr: String::new(),
            data_dir: dir.to_path_buf(),
            user: "u".into(),
            password: "p".into(),
            clusters_file: None,
            clusters: None,
            gateway: None,
            client_ip_header: None,
            max_connections: MAX_CONNECTIONS,
            sync_delay: Duration::ZERO,
            memory_limit: 16 << 20,
            flush_interval: Duration::from_secs(600),
            max_disk: None,
            max_age: None,
            cluster_quota: None,
            remote: None,
            log_on_s3: false,
        }
    }
}
