//! Opens log files, but not what a link of another user leads to. The agent often runs as root, so
//! whoever can write to a watched directory could otherwise send any file to the server.

use std::{
    ffi::{CStr, CString, OsStr, OsString},
    fs::{File, Metadata},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::MetadataExt,
        },
    },
    path::{Path, PathBuf},
};

/// As many as Linux follows.
const MAX_LINKS: usize = 40;
const CURRENT: &CStr = c"";

fn open_at(dir: Option<&File>, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
    let dir = dir.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    let name = CString::new(name.as_bytes())?;
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: the name ends with a zero, and the new file has no other owner
    unsafe {
        match libc::openat(dir, name.as_ptr(), flags) {
            -1 => Err(io::Error::last_os_error()),
            file => Ok(File::from_raw_fd(file)),
        }
    }
}

fn read_link(link: &File) -> io::Result<PathBuf> {
    let mut bytes = vec![0_u8; libc::PATH_MAX as usize];
    let start = bytes.as_mut_ptr().cast();
    // SAFETY: at most this many bytes are written
    let length =
        unsafe { libc::readlinkat(link.as_raw_fd(), CURRENT.as_ptr(), start, bytes.len()) };
    let length = usize::try_from(length).map_err(|_| io::Error::last_os_error())?;
    bytes.truncate(length);
    Ok(OsString::from_vec(bytes).into())
}

fn parts(path: &Path) -> impl Iterator<Item = OsString> {
    path.components().rev().map(|c| c.as_os_str().to_owned())
}

/// Links of root and of the agent's own user are followed, and those of others only to their own
/// files.
pub fn open(path: &Path) -> io::Result<File> {
    // SAFETY: this always works
    let user = unsafe { libc::geteuid() };
    open_trusting(path, &[0, user])
}

/// Whether this is a file that the links to it may lead to.
fn check(metadata: &Metadata, owners: &[u32], trusted: &[u32]) -> io::Result<()> {
    if !metadata.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let is_bad = |owner: &&u32| !trusted.contains(owner) && **owner != metadata.uid();
    match owners.iter().find(is_bad) {
        Some(owner) => {
            let message = format!("user {owner} made a link to this file of another user");
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        None => Ok(()),
    }
}

/// Takes one part of the path at a time, so that nobody can exchange one after the check.
fn open_trusting(path: &Path, trusted: &[u32]) -> io::Result<File> {
    let mut left: Vec<OsString> = parts(path).collect();
    let (mut dir, mut links, mut owners) = (None, 0, vec![]);
    while let Some(name) = left.pop() {
        let next = open_at(dir.as_ref(), &name, libc::O_PATH)?;
        let metadata = next.metadata()?;
        if metadata.is_symlink() {
            links += 1;
            if links > MAX_LINKS {
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }
            owners.push(metadata.uid());
            left.extend(parts(&read_link(&next)?));
        } else if left.is_empty() {
            // before it is opened, since that alone can change something, such as for a device
            check(&metadata, &owners, trusted)?;
            // does not wait for the other side of a pipe
            let file = open_at(dir.as_ref(), &name, libc::O_RDONLY | libc::O_NONBLOCK)?;
            // it may be another one by now
            check(&file.metadata()?, &owners, trusted)?;
            return Ok(file);
        } else {
            dir = Some(next);
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::Read,
        os::unix::fs::{chown, symlink},
    };

    use super::*;

    fn read(path: &Path, trusted: &[u32]) -> io::Result<String> {
        let mut text = String::new();
        open_trusting(path, trusted)?.read_to_string(&mut text)?;
        Ok(text)
    }

    #[test]
    fn follows_links_only_to_files_of_their_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        fs::create_dir(path("dir")).unwrap();
        fs::write(path("dir/own"), "own").unwrap();
        let user = fs::metadata(path("dir")).unwrap().uid();
        // only root can give a file away, and others have files of root to try
        let foreign = match user {
            0 => {
                fs::write(path("foreign"), "foreign").unwrap();
                chown(path("foreign"), Some(1234), None).unwrap();
                path("foreign")
            }
            _ => "/etc/passwd".into(),
        };
        assert_eq!(read(&path("dir/own"), &[]).unwrap(), "own");
        assert!(read(&foreign, &[]).is_ok());

        symlink("dir/../dir/own", path("a")).unwrap();
        symlink(path("a"), path("b")).unwrap();
        symlink("dir", path("c")).unwrap();
        for name in ["a", "b", "c/own"] {
            assert_eq!(read(&path(name), &[]).unwrap(), "own");
        }

        symlink(&foreign, path("x")).unwrap();
        symlink("x", path("y")).unwrap();
        symlink(foreign.parent().unwrap(), path("z")).unwrap();
        let below = Path::new("z").join(foreign.file_name().unwrap());
        for name in [Path::new("x"), Path::new("y"), &below] {
            let path = dir.path().join(name);
            let error = read(&path, &[]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(read(&path, &[user]).is_ok());
        }
    }

    #[test]
    fn opens_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loop");
        symlink("loop", &path).unwrap();
        assert!(read(&path, &[]).is_err());
        assert!(read(dir.path(), &[]).is_err());
        assert!(read(&dir.path().join("none"), &[]).is_err());
        let pipe = dir.path().join("pipe");
        let name = CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: the name ends with a zero
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(read(&pipe, &[]).is_err());
    }
}
