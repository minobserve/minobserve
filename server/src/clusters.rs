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

//! The logins with which other clusters can write, but not read. All that they write gets the name
//! of its cluster from here, so that no cluster can pass for another.

use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::SystemTime,
};

use serde_json::{Map, Value};

use crate::logins::problem_of;

/// The field of a log record and the label of a metric with the name of the cluster.
pub const CLUSTER: &str = "cluster";

/// What changes with the file.
type Version = Option<(SystemTime, u64, u64)>;

struct List {
    version: Version,
    passwords: BTreeMap<String, String>,
}

pub struct Clusters {
    /// None if the list came without a file, and so never changes.
    path: Option<PathBuf>,
    /// The login that can do everything, whose name no cluster can have.
    user: String,
    list: Mutex<List>,
}

fn version(path: &Path) -> Version {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len(), metadata.ino()))
}

pub fn is_name(name: &str) -> bool {
    let is_valid = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    // the log keeps the length in a byte
    !name.is_empty() && name.len() < 256 && name.chars().all(is_valid)
}

/// Reads one `name:password` per line. Mistakes are reported by line, since the text is secret.
fn parse(text: &str, user: &str) -> Result<BTreeMap<String, String>, String> {
    let mut passwords = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let problem = |text: &str| format!("line {}: {text}", index + 1);
        let (name, password) = line
            .split_once(':')
            .filter(|(_, password)| !password.is_empty())
            .ok_or_else(|| problem("it has to be like name:password"))?;
        if let Some(weak) = problem_of(password) {
            return Err(problem(&weak));
        }
        if !is_name(name) {
            return Err(problem("a name has up to 255 letters, digits and -_. only"));
        }
        if name == user {
            return Err(problem("this is the name of the main login"));
        }
        let known = passwords.insert(name.to_string(), password.to_string());
        if known.is_some() {
            return Err(problem("this cluster is there twice"));
        }
    }
    Ok(passwords)
}

fn read(path: &Path, user: &str) -> Result<BTreeMap<String, String>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    parse(&text, user)
}

impl Clusters {
    /// Of a list that can also have spaces between the clusters, as it fits into a variable.
    pub fn from_text(text: &str, user: &str) -> Result<Self, String> {
        let lines = text
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'));
        let lines: Vec<&str> = lines.flat_map(str::split_whitespace).collect();
        let passwords = parse(&lines.join("\n"), user)?;
        Ok(Self {
            path: None,
            user: user.to_string(),
            list: Mutex::new(List {
                version: None,
                passwords,
            }),
        })
    }

    pub fn open(path: PathBuf, user: &str) -> io::Result<Self> {
        let version = version(&path);
        let passwords = read(&path, user)
            .map_err(|e| io::Error::other(format!("{} is not valid: {e}", path.display())))?;
        Ok(Self {
            path: Some(path),
            user: user.to_string(),
            list: Mutex::new(List { version, passwords }),
        })
    }

    /// The list as the file has it now. While the file is not valid, the last valid list counts.
    fn list(&self) -> MutexGuard<'_, List> {
        let mut list = self
            .list
            .lock()
            .expect("no thread panics while it has this");
        let Some(path) = &self.path else {
            return list;
        };
        let version = version(path);
        if version != list.version {
            list.version = version;
            match read(path, &self.user) {
                Ok(passwords) => {
                    println!("{} clusters can write now", passwords.len());
                    list.passwords = passwords;
                }
                Err(error) => eprintln!("The list of clusters stays as it was: {error}"),
            }
        }
        list
    }

    pub fn password(&self, name: &str) -> Option<String> {
        self.list().passwords.get(name).cloned()
    }
}

/// Sets the cluster of a log record. What the record had there gets another name.
pub fn set_field(record: &mut Map<String, Value>, cluster: &str) {
    if let Some(own) = record.insert(CLUSTER.to_string(), cluster.into()) {
        let mut name = format!("{CLUSTER}_");
        while record.contains_key(&name) {
            name.push('_');
        }
        record.insert(name, own);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn follows_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clusters");
        fs::write(&path, "# all\n\nberlin-3:a:b-secret-123\n").unwrap();
        let clusters = Clusters::open(path.clone(), "admin").unwrap();
        assert_eq!(
            clusters.password("berlin-3").as_deref(),
            Some("a:b-secret-123")
        );
        fs::write(&path, "paris:secret-12345\nberlin-3:new-password\n").unwrap();
        assert_eq!(
            clusters.password("berlin-3").as_deref(),
            Some("new-password")
        );
        fs::write(&path, "paris:secret-12345\nbroken\n").unwrap();
        assert_eq!(
            clusters.password("berlin-3").as_deref(),
            Some("new-password")
        );
        fs::write(&path, "paris:secret-12345\n").unwrap();
        assert!(clusters.password("berlin-3").is_none() && clusters.password("paris").is_some());
    }

    #[test]
    fn needs_no_file() {
        let clusters = Clusters::from_text(
            "# all of them\nberlin-3:a:b-secret-123 paris:c-secret-123\n",
            "admin",
        )
        .unwrap();
        assert_eq!(
            clusters.password("berlin-3").as_deref(),
            Some("a:b-secret-123")
        );
        assert_eq!(clusters.password("paris").as_deref(), Some("c-secret-123"));
        assert!(clusters.password("rome").is_none());
        assert!(Clusters::from_text("admin:x-secret-123", "admin").is_err());
    }

    #[test]
    fn the_documented_lists_are_valid() {
        let server = include_str!("../README.md");
        let list = server
            .split("```\n")
            .find(|part| part.starts_with("berlin-3:"));
        let cloudflare = include_str!("../../deploy/cloudflare/README.md");
        let after = cloudflare.split_once("MINOBSERVE_CLUSTERS=\"").unwrap().1;
        for list in [list.unwrap(), after.split('"').next().unwrap()] {
            let clusters = Clusters::from_text(list, "admin").unwrap();
            assert!(
                clusters.password("berlin-3").is_some() && clusters.password("paris-1").is_some()
            );
        }
    }

    #[test]
    fn mistakes_do_not_show_the_password() {
        for text in [
            "a:pw-secret-123\na:pw-secret-123",
            "admin:pw-secret-123",
            "a b:pw-secret-123",
            ":pw",
            "pw",
            "a:",
            "a:pw",
            "a:pw-change-me-1",
        ] {
            let error = parse(text, "admin").unwrap_err();
            assert!(
                error.starts_with("line ") && !error.contains("pw"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_record_cannot_choose_its_cluster() {
        let Value::Object(mut record) = json!({ "cluster": 7, "cluster_": "x" }) else {
            unreachable!()
        };
        set_field(&mut record, "berlin");
        let expected = json!({ "cluster": "berlin", "cluster_": "x", "cluster__": 7 });
        assert_eq!(Value::Object(record), expected);
    }
}
