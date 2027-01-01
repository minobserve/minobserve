//! The replies to `--help` and `--version`.

/// A row of the table of settings, such as ``| `NAME` | default | meaning |``.
fn setting(row: &str) -> Option<String> {
    let cells = row.strip_prefix("| `")?.strip_suffix('|')?;
    let mut text = String::new();
    // links lead to parts of the README, so only their text is of use here
    for part in cells.replace(['`', '['], "").split("](") {
        let is_first = text.is_empty();
        let end = part.find(')').filter(|_| !is_first);
        text.push_str(end.map_or(part, |end| &part[end + 1..]));
    }
    let cells: Vec<&str> = text.splitn(3, '|').map(str::trim).collect();
    let [names, default, meaning] = cells[..] else {
        return None;
    };
    let mut lines = format!("  {names}");
    if !default.is_empty() {
        lines += &format!("\n      Default: {default}");
    }
    if !meaning.is_empty() {
        lines += &format!("\n      {meaning}");
    }
    Some(lines)
}

/// What to print instead of starting, if there is an argument.
pub fn answer(
    mut arguments: impl Iterator<Item = String>,
    name: &str,
    version: &str,
    readme: &str,
) -> Result<Option<String>, String> {
    let Some(argument) = arguments.next() else {
        return Ok(None);
    };
    match argument.as_str() {
        "--version" | "-V" => Ok(Some(format!("{name} {version}"))),
        "--help" | "-h" => {
            let settings: Vec<_> = readme.lines().filter_map(setting).collect();
            Ok(Some(format!(
                "{name} {version}\n\nAll settings are environment variables:\n\n{}\n\n\
                 More: https://github.com/minobserve/minobserve",
                settings.join("\n")
            )))
        }
        _ => Err(format!(
            "{argument} is not known. All settings are environment variables, see --help"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(argument: &str) -> Result<Option<String>, String> {
        let readme = "# Title\n| Variable | Default | |\n|---|---|---|\n\
                      | `A`, `B` | | the login, see [below](#x) and [there](y) |\n| `C` | 5 | |\n";
        answer([argument.to_string()].into_iter(), "app", "1.0", readme)
    }

    #[test]
    fn replies_to_arguments() {
        assert_eq!(answer([].into_iter(), "app", "1.0", ""), Ok(None));
        assert_eq!(ask("--version"), Ok(Some("app 1.0".into())));
        assert!(ask("--port").is_err());
        let help = ask("--help").unwrap().unwrap();
        let expected = "  A, B\n      the login, see below and there\n  C\n      Default: 5\n";
        assert!(help.contains(expected), "{help}");
    }
}
