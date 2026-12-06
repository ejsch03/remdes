//! What the server keeps between runs (on Linux: the screen-sharing choice).

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

/// Where a file is kept.
pub fn state_path(name: &str) -> Option<PathBuf> {
    let dir = |variable| {
        let dir = std::env::var_os(variable).map(PathBuf::from);
        dir.filter(|dir| dir.is_absolute())
    };
    let state = dir("XDG_STATE_HOME").or_else(|| Some(dir("HOME")?.join(".local/state")));
    Some(state?.join("remdes").join(name))
}

/// Writes a file that only the user may read, all of it or none.
pub fn save(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let new = path.with_extension("new");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&new)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(new, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::util::random;

    #[test]
    fn saved_files_are_private_and_whole() {
        let name = format!("remdes-test-{:016x}", u64::from_le_bytes(random()));
        let dir = std::env::temp_dir().join(name);
        let path = dir.join("remdes").join("screencast-token");
        save(&path, b"first").unwrap();
        save(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let files = fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(files, 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
