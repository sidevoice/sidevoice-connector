//! Unix: a third party's endpoint is a Unix socket, named by its absolute path. Its server is this user's when the
//! socket file is this user's and the kernel's credentials of the connection say the peer runs as this user.

use super::ForeignStream;
use crate::platform::user::{User, UserId};
use interprocess::local_socket::traits::StreamCommon as _;
use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;

/// This OS's third-party endpoints.
pub struct Os;

impl super::Foreign for Os {
    fn check(route: &OsStr) -> io::Result<()> {
        if Path::new(route).is_absolute() {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not an absolute socket path: {route:?}"),
        ))
    }

    // Both: the peer's credentials are what the kernel vouches for at this connection (a file can be swapped after
    // it is judged); the file is what the route names, refused when another user owns it whoever serves it. A route
    // may be a symlink (a server may publish its socket through a link): the link and what it resolves to must both be
    // this user's.
    fn served_by_this_user(route: &OsStr, stream: &ForeignStream) -> io::Result<bool> {
        let user = UserId::current();
        Ok(owned_socket(Path::new(route), |path| user.owns_path(path))?
            && stream.peer_creds()?.euid() == Some(rustix::process::geteuid().as_raw()))
    }
}

/// Whether `path` is a socket, or a link to one, with the link and the socket both `owns`ed.
fn owned_socket(path: &Path, owns: impl Fn(&Path) -> io::Result<bool>) -> io::Result<bool> {
    let target = std::fs::canonicalize(path)?;
    Ok(std::fs::metadata(&target)?.file_type().is_socket() && owns(path)? && owns(&target)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::ipc::{Address, Channel, Channels, Endpoint};
    use std::path::PathBuf;

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        dir
    }

    fn user_owns(path: &Path) -> io::Result<bool> {
        UserId::current().owns_path(path)
    }

    #[tokio::test]
    async fn a_symlink_to_this_users_socket_is_owned() {
        let dir = private_dir();
        let socket = PathBuf::from(Endpoint::new(dir.path(), "real").to_string());
        let _listener = Channels::listen(&socket.to_str().unwrap().parse().unwrap()).unwrap();
        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&socket, &link).unwrap();
        assert!(owned_socket(&socket, user_owns).unwrap());
        assert!(owned_socket(&link, user_owns).unwrap());
    }

    #[tokio::test]
    async fn a_symlink_whose_target_another_user_owns_is_refused() {
        let dir = private_dir();
        let socket = PathBuf::from(Endpoint::new(dir.path(), "real").to_string());
        let _listener = Channels::listen(&socket.to_str().unwrap().parse().unwrap()).unwrap();
        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&socket, &link).unwrap();
        let target = std::fs::canonicalize(&socket).unwrap();
        // The link is this user's; only the socket it resolves to is someone else's.
        assert!(!owned_socket(&link, |path| Ok(path != target)).unwrap());
    }

    #[tokio::test]
    async fn a_symlink_another_user_owns_is_refused_even_to_this_users_socket() {
        let dir = private_dir();
        let socket = PathBuf::from(Endpoint::new(dir.path(), "real").to_string());
        let _listener = Channels::listen(&socket.to_str().unwrap().parse().unwrap()).unwrap();
        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&socket, &link).unwrap();
        // The socket it resolves to is this user's; only the link is someone else's.
        assert!(!owned_socket(&link, |path| Ok(path != link.as_path())).unwrap());
    }

    #[test]
    fn a_symlink_to_something_that_is_no_socket_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain");
        std::fs::write(&file, b"").unwrap();
        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(!owned_socket(&link, user_owns).unwrap());
    }
}
