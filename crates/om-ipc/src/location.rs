//! Where the daemon keeps its files. The daemon and its clients must agree on this.

use std::path::PathBuf;

/// `OM_DEMO=1`: sample data, kept apart from real data.
pub fn is_demo(variable: impl Fn(&str) -> Option<String>) -> bool {
    variable("OM_DEMO").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// `$OM_HOME`, or `~/.om`, or `~/.om-demo` in demo mode.
///
/// Demo mode with `OM_HOME` is refused: sample orders must never land in a real ledger.
pub fn home(variable: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    let chosen = variable("OM_HOME");
    let folder = if is_demo(&variable) {
        if chosen.is_some() {
            return Err("OM_DEMO uses its own folder; unset OM_HOME or OM_DEMO".into());
        }
        ".om-demo"
    } else {
        ".om"
    };
    Ok(chosen.map_or_else(
        || {
            variable("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(folder)
        },
        PathBuf::from,
    ))
}

/// The chosen socket, `$OM_SOCKET`, or `core.sock` in the home folder.
///
/// Demo mode has one socket. Any other is refused, wherever it was named: a demo command must never
/// reach the daemon that holds real data.
pub fn socket(
    variable: impl Fn(&str) -> Option<String>,
    chosen: Option<PathBuf>,
) -> Result<PathBuf, String> {
    let default = home(&variable)?.join("core.sock");
    let chosen = chosen.or_else(|| variable("OM_SOCKET").map(PathBuf::from));
    match chosen {
        Some(path) if is_demo(&variable) && path != default => Err(format!(
            "OM_DEMO uses only the socket '{}', not '{}'; unset OM_DEMO, or unset OM_SOCKET and leave out --socket",
            default.display(),
            path.display()
        )),
        Some(path) => Ok(path),
        None => Ok(default),
    }
}

/// An environment variable's trimmed value. Empty counts as unset.
pub fn environment(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn home_with(set: &[(&str, &str)]) -> Result<PathBuf, String> {
        home(|name| {
            set.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn demo_data_never_shares_a_folder_with_real_data() {
        let user = ("HOME", "/u");
        assert_eq!(home_with(&[user]).unwrap(), Path::new("/u/.om"));
        assert_eq!(
            home_with(&[user, ("OM_HOME", "/data")]).unwrap(),
            Path::new("/data")
        );
        assert_eq!(
            home_with(&[user, ("OM_DEMO", "1")]).unwrap(),
            Path::new("/u/.om-demo")
        );
        assert!(home_with(&[user, ("OM_DEMO", "1"), ("OM_HOME", "/data")]).is_err());
    }

    #[test]
    fn a_demo_command_cannot_reach_the_real_daemon() {
        let find = |set: &[(&str, &str)], chosen: Option<&str>| {
            socket(
                |name| {
                    set.iter()
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| value.to_string())
                },
                chosen.map(PathBuf::from),
            )
        };
        let (user, demo) = (("HOME", "/u"), ("OM_DEMO", "1"));
        let inherited = ("OM_SOCKET", "/u/.om/core.sock");
        let demo_socket = "/u/.om-demo/core.sock";

        assert!(find(&[user, demo, inherited], None).is_err());
        assert!(find(&[user, demo], Some("/u/.om/core.sock")).is_err());
        assert!(find(&[user, demo], Some("/u/.om-demo/../.om/core.sock")).is_err());
        assert_eq!(find(&[user, demo], None).unwrap(), Path::new(demo_socket));
        assert_eq!(
            find(&[user, demo, inherited], Some(demo_socket)).unwrap(),
            Path::new(demo_socket)
        );

        assert_eq!(
            find(&[user, inherited], None).unwrap(),
            Path::new("/u/.om/core.sock")
        );
        assert_eq!(
            find(&[user, ("OM_HOME", "/data")], None).unwrap(),
            Path::new("/data/core.sock")
        );
        assert_eq!(
            find(&[user, inherited], Some("/tmp/x")).unwrap(),
            Path::new("/tmp/x")
        );
    }
}
