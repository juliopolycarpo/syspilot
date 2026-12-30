//! What is left in a folder, and what Windows Installer says about one it
//! could not remove.

use std::fs;
use std::path::Path;

use crate::utf16::decode_utf16_le;

/// Calls `visit` with the path relative to `folder` and the name of every
/// file and folder under it, hidden ones included. A folder that can't be
/// read is handed to `unreadable`. Links are named, not followed.
fn walk(
    root: &Path,
    folder: &Path,
    visit: &mut impl FnMut(&Path, &str),
    unreadable: &mut impl FnMut(&Path),
) {
    let Ok(entries) = fs::read_dir(folder) else {
        unreadable(folder);
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        visit(path.strip_prefix(root).unwrap_or(&path), &entry.file_name().to_string_lossy());
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            walk(root, &path, visit, unreadable);
        }
    }
}

/// The paths, relative to `folder`, of everything under it whose name starts
/// with a dot, at any depth: what a build leaves, such as `.cargo-lock`.
pub fn dot_named_items(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    walk(
        folder,
        folder,
        &mut |path, name| {
            if name.starts_with('.') {
                found.push(path.display().to_string());
            }
        },
        &mut |_| {},
    );
    found.sort();
    found
}

/// The names of everything under `folder`; none when it doesn't exist, and
/// its own name when it is a file. A folder that can't be read is named as
/// `unreadable: <path>`, so that a check built on this says what it could not
/// look at.
pub fn leftover_names(folder: &Path) -> Vec<String> {
    if !folder.exists() {
        return Vec::new();
    }
    if folder.is_file() {
        return vec![folder.file_name().unwrap_or_default().to_string_lossy().into_owned()];
    }
    let mut names = Vec::new();
    let mut closed = Vec::new();
    walk(folder, folder, &mut |_, name| names.push(name.to_owned()), &mut |path| {
        closed.push(format!("unreadable: {}", path.display()));
    });
    names.sort();
    names.extend(closed);
    names
}

/// What a verbose Windows Installer log says about folders it could not
/// remove, one line for each distinct failure with how often it happened,
/// such as `45 x Windows error 32 removing C:\Program Files\X\`.
///
/// Windows Installer notes each as `1: 2327 2: <Windows error> 3: <folder>`;
/// error 32 is a sharing violation (something holds the folder open, or runs
/// with it as its current folder) and 145 is "not empty". A log that is
/// missing is named, so the reader doesn't take it for a clean one.
pub fn installer_folder_findings(log: &Path) -> Vec<String> {
    let Ok(bytes) = fs::read(log) else {
        return vec![format!("no installer log at {}", log.display())];
    };
    let mut counts: Vec<(String, usize)> = Vec::new();
    for line in decode_utf16_le(&bytes).lines() {
        let Some((_, note)) = line.split_once("1: 2327 2: ") else { continue };
        let Some((error, folder)) = note.split_once(" 3: ") else { continue };
        let finding = format!("Windows error {error} removing {}", folder.trim_end());
        match counts.iter_mut().find(|(known, _)| *known == finding) {
            Some((_, count)) => *count += 1,
            None => counts.push((finding, 1)),
        }
    }
    counts.into_iter().map(|(finding, count)| format!("{count} x {finding}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bounded::system32;
    use crate::scratch::ScratchDir;
    use crate::utf16::encode_utf16_le;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    fn write(root: &Path, file: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x").unwrap();
    }

    #[test]
    fn names_come_from_the_folder_alone() {
        let scratch = ScratchDir::create("leftovers-test").unwrap();
        let root = scratch.path();
        // A namesake of the missing folder, deeper in its parent.
        write(root, r"deeper\gone.x\inside.txt");
        write(root, r"kept\sub\a.txt");
        write(root, r"with [brackets]\b.txt");
        fs::create_dir(root.join("empty")).unwrap();
        assert_eq!(leftover_names(&root.join("gone.x")), Vec::<String>::new());
        assert_eq!(leftover_names(&root.join("empty")), Vec::<String>::new());
        assert_eq!(leftover_names(&root.join("kept")), ["a.txt", "sub"]);
        assert_eq!(leftover_names(&root.join(r"kept\sub\a.txt")), ["a.txt"]);
        assert_eq!(leftover_names(&root.join("with [brackets]")), ["b.txt"]);
    }

    #[test]
    fn dot_named_items_are_found_at_any_depth() {
        let scratch = ScratchDir::create("leftovers-test").unwrap();
        for file in [r"runtime\.cache\x", r"runtime\plain.d\a.dot", r"runtime\.lock", ".cargo-lock"]
        {
            write(scratch.path(), file);
        }
        assert_eq!(
            dot_named_items(scratch.path()),
            [".cargo-lock", r"runtime\.cache", r"runtime\.lock"]
        );
        assert_eq!(dot_named_items(&scratch.path().join(r"runtime\plain.d")), Vec::<String>::new());
    }

    /// A folder whose listing is denied to this user until it is dropped.
    struct ClosedFolder {
        path: PathBuf,
        user: String,
    }

    fn icacls(path: &Path, arguments: &[&str]) {
        let status = Command::new(system32("icacls.exe").unwrap())
            .arg(path)
            .args(arguments)
            .stdout(Stdio::null())
            .status();
        assert!(status.unwrap().success(), "(icacls): {arguments:?} on {}", path.display());
    }

    impl ClosedFolder {
        fn create(path: PathBuf) -> Self {
            fs::create_dir_all(&path).unwrap();
            let domain = std::env::var("USERDOMAIN").unwrap();
            let user = format!(r"{domain}\{}", std::env::var("USERNAME").unwrap());
            icacls(&path, &["/deny", &format!("{user}:(RD)")]);
            Self { path, user }
        }
    }

    impl Drop for ClosedFolder {
        fn drop(&mut self) {
            icacls(&self.path, &["/remove:d", &self.user]);
        }
    }

    #[test]
    fn a_folder_that_cannot_be_read_is_named() {
        let scratch = ScratchDir::create("leftovers-test").unwrap();
        let locked = scratch.path().join("locked");
        let closed = ClosedFolder::create(locked.join("closed"));
        if fs::read_dir(&closed.path).is_ok() {
            // SeBackupPrivilege is enabled, as in a shell started from an
            // elevated Git Bash: this process reads through the ACL.
            println!("skipped: this process reads folders it is denied");
            return;
        }
        assert_eq!(
            leftover_names(&locked),
            ["closed".to_owned(), format!("unreadable: {}", closed.path.display())]
        );
    }

    #[test]
    fn an_installer_log_is_summed_up_by_failure() {
        let scratch = ScratchDir::create("leftovers-test").unwrap();
        let log = scratch.path().join("remove.log");
        let lines = [
            r"MSI (s) (AC:30) [07:49:22:092]: Note: 1: 2327 2: 32 3: C:\Program Files\X\ ",
            "MSI (s) (AC:30) [07:49:22:094]: Note: 1: 2318 2:  ",
            r"MSI (s) (AC:30) [07:49:22:094]: Note: 1: 2327 2: 32 3: C:\Program Files\X\ ",
            r"MSI (s) (AC:30) [07:49:22:096]: Note: 1: 2327 2: 145 3: C:\Program Files\X\sub\",
        ];
        fs::write(&log, encode_utf16_le(&lines.join("\r\n"))).unwrap();
        assert_eq!(
            installer_folder_findings(&log),
            [
                r"2 x Windows error 32 removing C:\Program Files\X\",
                r"1 x Windows error 145 removing C:\Program Files\X\sub\"
            ]
        );
        fs::write(&log, encode_utf16_le(lines[1])).unwrap();
        assert_eq!(installer_folder_findings(&log), Vec::<String>::new());
        let absent = scratch.path().join("absent.log");
        assert_eq!(
            installer_folder_findings(&absent),
            [format!("no installer log at {}", absent.display())]
        );
    }
}
