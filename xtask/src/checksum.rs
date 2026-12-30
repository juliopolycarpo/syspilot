//! The checksum file published next to a package.

use std::fs;
use std::path::{Path, PathBuf};

use crate::sha256::sha256_file_hex;

/// `path` with `suffix` after its whole name: `a.msi` gives `a.msi.sig`.
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Writes `<file>.sha256` and returns the hash. It holds the one line
/// `sha256sum -c` reads: the hash, two spaces, the file's name and a line
/// feed. A carriage return would be taken for a part of the name (#76).
pub fn write_checksum(file: &Path) -> Result<String, String> {
    let failed = |path: &Path, error: std::io::Error| {
        format!("(checksum): cannot process {}: {error}", path.display())
    };
    let hash = sha256_file_hex(file).map_err(|error| failed(file, error))?;
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let target = with_suffix(file, ".sha256");
    fs::write(&target, format!("{hash}  {name}\n")).map_err(|error| failed(&target, error))?;
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;

    #[test]
    fn the_line_is_what_sha256sum_reads() {
        let scratch = ScratchDir::create("checksum-test").unwrap();
        let package = scratch.path().join("SysPilot-[0.0.0]-x64.msi");
        fs::write(&package, "abc").unwrap();
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(write_checksum(&package).as_deref(), Ok(hash));
        assert_eq!(
            fs::read(scratch.path().join("SysPilot-[0.0.0]-x64.msi.sha256")).unwrap(),
            format!("{hash}  SysPilot-[0.0.0]-x64.msi\n").as_bytes()
        );
    }

    #[test]
    fn a_missing_file_is_named() {
        let message = write_checksum(Path::new("no-such-package.msi")).unwrap_err();
        assert!(
            message.starts_with("(checksum): cannot process no-such-package.msi: "),
            "{message}"
        );
    }
}
