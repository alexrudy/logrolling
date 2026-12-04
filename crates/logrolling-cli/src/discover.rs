//! Finding services in the runtime directory.

use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Service {
    pub name: String,
    /// Unknown for sockets not named `<service>-<pid>.sock`.
    pub pid: Option<u32>,
    pub path: PathBuf,
    /// Whether we are allowed to connect.
    pub accessible: bool,
}

/// The live services in `dir`, removing any sockets nothing is listening on.
pub fn services(dir: &Path) -> Result<Vec<Service>, String> {
    let error = |e| format!("cannot read {}: {e}", dir.display());
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(error(e)),
    };
    let mut services = Vec::new();
    for entry in entries {
        let path = entry.map_err(error)?.path();
        if path.extension().is_none_or(|e| e != "sock") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let accessible = match UnixStream::connect(&path) {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => false,
            Err(e) => {
                if e.kind() == io::ErrorKind::ConnectionRefused {
                    // Fails harmlessly if the socket belongs to someone else.
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
        };
        let (name, pid) = parse_stem(stem);
        services.push(Service {
            name,
            pid,
            path,
            accessible,
        });
    }
    services.sort_by(|a, b| (&a.name, a.pid).cmp(&(&b.name, b.pid)));
    Ok(services)
}

fn parse_stem(stem: &str) -> (String, Option<u32>) {
    match stem.rsplit_once('-') {
        Some((name, pid)) if !name.is_empty() => match pid.parse() {
            Ok(pid) => (name.to_owned(), Some(pid)),
            Err(_) => (stem.to_owned(), None),
        },
        _ => (stem.to_owned(), None),
    }
}

/// Pick the service meant by `wanted`: a name, or `name-pid` to choose an instance.
/// With nothing wanted, there must be exactly one.
pub fn select<'a>(services: &'a [Service], wanted: Option<&str>) -> Result<&'a Service, String> {
    let matches: Vec<_> = services
        .iter()
        .filter(|s| {
            wanted.is_none_or(|wanted| {
                s.name == wanted
                    || s.path
                        .file_stem()
                        .is_some_and(|stem| stem.to_str() == Some(wanted))
            })
        })
        .collect();
    let list = |services: &[&Service]| -> String {
        services
            .iter()
            .filter_map(|s| s.path.file_stem()?.to_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match (matches.as_slice(), wanted) {
        ([service], _) => Ok(service),
        ([], Some(wanted)) => Err(format!(
            "no service named {wanted:?}; see `logrolling list`"
        )),
        ([], None) => Err("no services found".into()),
        (several, _) => Err(format!(
            "several services match, choose one of: {}",
            list(several)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(stem: &str) -> Service {
        let (name, pid) = parse_stem(stem);
        Service {
            name,
            pid,
            path: format!("/x/{stem}.sock").into(),
            accessible: true,
        }
    }

    #[test]
    fn stems() {
        assert_eq!(parse_stem("my-app-42"), ("my-app".into(), Some(42)));
        assert_eq!(parse_stem("my-app"), ("my-app".into(), None));
        assert_eq!(parse_stem("plain"), ("plain".into(), None));
    }

    #[test]
    fn selection() {
        let services = [service("a-1"), service("a-2"), service("b-3")];
        assert_eq!(select(&services, Some("b")).unwrap().pid, Some(3));
        assert_eq!(select(&services, Some("a-2")).unwrap().pid, Some(2));
        assert!(
            select(&services, Some("a"))
                .unwrap_err()
                .contains("a-1, a-2")
        );
        assert!(select(&services, Some("c")).is_err());
        assert!(select(&services, None).is_err());
        assert!(select(&services[2..], None).is_ok());
        assert!(select(&[], None).is_err());
    }
}
