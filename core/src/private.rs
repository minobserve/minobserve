//! A directory that only its owner can read.

use std::{
    fs::{self, DirBuilder, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
};

/// Creates the directory, or takes the rights of others away. Volumes often exist already.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    if fs::metadata(dir)?.permissions().mode() & 0o077 == 0 {
        return Ok(());
    }
    if let Err(error) = fs::set_permissions(dir, Permissions::from_mode(0o700)) {
        let dir = dir.display();
        eprintln!("Other users may be able to read {dir}, which cannot be changed: {error}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_rights_of_others_away() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("a/b");
        let mode = || fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        create_private_dir(&dir).unwrap();
        assert_eq!(mode(), 0o700);
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        create_private_dir(&dir).unwrap();
        assert_eq!(mode(), 0o700);
    }
}
