//! A directory that only its owner can read.

use std::{
    fs::{self, DirBuilder, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
};

/// Creates the directory, or takes the rights of others away from an empty one, such as a volume.
/// Other programs can need one with files. There, only what is created from now on is private.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    // SAFETY: this only changes the rights of what the process creates
    unsafe { libc::umask(0o077) };
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mode = fs::metadata(dir)?.permissions().mode();
    if mode & 0o077 == 0 {
        return Ok(());
    }
    let is_empty = fs::read_dir(dir)?.next().is_none();
    // one that many programs use, such as /tmp, can be empty too
    if is_empty && mode & 0o1000 == 0 {
        if let Err(error) = fs::set_permissions(dir, Permissions::from_mode(0o700)) {
            eprintln!("The rights of {} cannot be changed: {error}", dir.display());
        }
    } else if has_open_files(dir)? {
        let dir = dir.display();
        eprintln!(
            "Other users can read files in {dir}. If only this program uses it: chmod 700 {dir}"
        );
    }
    Ok(())
}

fn has_open_files(dir: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        // another program can delete its files at any time
        let metadata = entry?.metadata();
        if metadata.is_ok_and(|metadata| metadata.permissions().mode() & 0o077 != 0) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_rights_of_others_away() {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("a/b");
        let set = |mode| fs::set_permissions(&dir, Permissions::from_mode(mode)).unwrap();
        let mode = || fs::metadata(&dir).unwrap().permissions().mode() & 0o7777;
        create_private_dir(&dir).unwrap();
        assert_eq!(mode(), 0o700);
        set(0o755);
        create_private_dir(&dir).unwrap();
        assert_eq!(mode(), 0o700);

        // like /tmp, or the home directory of a user
        for shared in [0o1777, 0o755] {
            set(shared);
            create_private_dir(&dir).unwrap();
            assert_eq!(mode(), shared);
            let file = dir.join("lock");
            fs::write(&file, "").unwrap();
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o077, 0);
        }
    }
}
