//! Where sockets live.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The longest socket path accepted, the smallest limit among supported platforms.
pub const MAX_SOCKET_PATH_BYTES: usize = 103;

/// Where sockets go unless `LOGROLLING_DIR` says otherwise.
///
/// Shared by all users, so a client finds services whichever account runs them. It
/// usually has to be set up once by root: `install -d -m 1777 /var/lib/logrolling`.
pub const DEFAULT_RUNTIME_DIR: &str = "/var/lib/logrolling";

/// `$LOGROLLING_DIR`, else [`DEFAULT_RUNTIME_DIR`].
pub fn runtime_dir() -> PathBuf {
    runtime_dir_from(std::env::var_os("LOGROLLING_DIR"))
}

fn runtime_dir_from(explicit: Option<OsString>) -> PathBuf {
    explicit
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| PathBuf::from(DEFAULT_RUNTIME_DIR), PathBuf::from)
}

/// `<runtime-dir>/<service>-<pid>.sock` for this process.
pub fn default_socket_path(service: &str) -> io::Result<PathBuf> {
    validate_service_name(service)?;
    Ok(runtime_dir().join(format!("{service}-{}.sock", std::process::id())))
}

/// Service names become file names, so only `A-Za-z0-9._-` are allowed.
pub fn validate_service_name(service: &str) -> io::Result<()> {
    let valid = !service.is_empty()
        && !service.starts_with('.')
        && service
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if valid {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid service name {service:?}"),
        ))
    }
}

/// Create the directory for a socket with the given mode, if it does not exist.
///
/// Whoever may use the socket may also list and enter a new directory. An existing
/// directory is used as it is: this is a debugging tool, so ownership and permissions
/// are deliberately not checked.
pub fn create_dir(dir: &Path, socket_mode: u32) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut mode = 0o700;
    for class in [0o070, 0o007] {
        if socket_mode & class != 0 {
            mode |= class & 0o055;
        }
    }
    DirBuilder::new().recursive(true).mode(mode).create(dir)?;
    // The process umask must not decide who can attach.
    fs::set_permissions(dir, Permissions::from_mode(mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_dir_precedence() {
        let var = |s: &str| Some(OsString::from(s));
        let default = Path::new(DEFAULT_RUNTIME_DIR);
        assert_eq!(runtime_dir_from(var("/a")), Path::new("/a"));
        assert_eq!(runtime_dir_from(var("")), default);
        assert_eq!(runtime_dir_from(None), default);
    }

    #[test]
    fn service_names() {
        assert!(validate_service_name("my-app_2.0").is_ok());
        for bad in ["", ".hidden", "a/b", "..", "a b"] {
            assert!(validate_service_name(bad).is_err(), "{bad:?}");
        }
    }
}
