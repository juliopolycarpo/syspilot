//! Reads Windows Installer packages through its own database functions.

use std::path::Path;

use windows::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLUILEVEL_NONE, MSICONDITION_ERROR, MSICONDITION_FALSE, MSIDBOPEN_READONLY, MSIHANDLE,
    MSIOPENPACKAGEFLAGS_IGNOREMACHINESTATE, MsiDatabaseOpenViewW, MsiDoActionW,
    MsiEvaluateConditionW, MsiGetActiveDatabase, MsiGetPropertyW, MsiOpenDatabaseW,
    MsiOpenPackageExW, MsiRecordGetStringW, MsiSetInternalUI, MsiSetPropertyW, MsiViewExecute,
    MsiViewFetch,
};
use windows::core::{HSTRING, Owned, PWSTR};

const ERROR_SUCCESS: u32 = 0;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_NO_MORE_ITEMS: u32 = 259;

fn check(what: &str, code: u32) -> Result<(), String> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("(Windows Installer): expected {what} to succeed | received: error {code}"))
    }
}

/// Takes over a handle the installer just returned.
fn owned(handle: MSIHANDLE) -> Owned<MSIHANDLE> {
    // SAFETY: the callers pass a handle nothing else owns.
    unsafe { Owned::new(handle) }
}

/// The text a function writes into a buffer whose size it can ask for.
fn read_text(what: &str, mut read: impl FnMut(PWSTR, *mut u32) -> u32) -> Result<String, String> {
    let mut buffer = vec![0u16; 256];
    loop {
        let mut length = buffer.len() as u32;
        match read(PWSTR(buffer.as_mut_ptr()), &mut length) {
            // The length it reports doesn't count the NUL.
            ERROR_MORE_DATA => buffer = vec![0; length as usize + 1],
            code => {
                check(what, code)?;
                return Ok(String::from_utf16_lossy(&buffer[..length as usize]));
            }
        }
    }
}

/// The rows of a query, each as the text of its first `fields` fields.
fn rows(database: MSIHANDLE, query: &str, fields: u32) -> Result<Vec<Vec<String>>, String> {
    let mut view = MSIHANDLE::default();
    // SAFETY: `database` is open; `view` is a valid out-pointer.
    let code = unsafe { MsiDatabaseOpenViewW(database, &HSTRING::from(query), &mut view) };
    check(&format!("the query {query}"), code)?;
    let view = owned(view);
    // SAFETY: `view` is open; it takes no parameters.
    check("the query to run", unsafe { MsiViewExecute(*view, MSIHANDLE::default()) })?;
    let mut rows = Vec::new();
    loop {
        let mut record = MSIHANDLE::default();
        // SAFETY: `view` is open and ran; `record` is a valid out-pointer.
        let code = unsafe { MsiViewFetch(*view, &mut record) };
        if code == ERROR_NO_MORE_ITEMS {
            return Ok(rows);
        }
        check("a row to be read", code)?;
        let record = owned(record);
        rows.push(
            (1..=fields)
                .map(|field| {
                    read_text("a field to be read", |buffer, length| {
                        // SAFETY: `record` is open; `buffer` is writable for
                        // `*length` units.
                        unsafe { MsiRecordGetStringW(*record, field, Some(buffer), Some(length)) }
                    })
                })
                .collect::<Result<_, _>>()?,
        );
    }
}

/// An installer package or database, open for reading.
pub struct Package(Owned<MSIHANDLE>);

impl Package {
    /// Opens the file `path`.
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut database = MSIHANDLE::default();
        // SAFETY: the path outlives the call; the mode is one of the
        // constants the function takes in place of a string; `database` is a
        // valid out-pointer.
        let code =
            unsafe { MsiOpenDatabaseW(&HSTRING::from(path), MSIDBOPEN_READONLY, &mut database) };
        check(&format!("{} to open as a package", path.display()), code)?;
        Ok(Self(owned(database)))
    }

    /// One value of its `Property` table, or `None` when it has no such
    /// property.
    pub fn property(&self, name: &str) -> Result<Option<String>, String> {
        if name.is_empty() || !name.chars().all(|unit| unit.is_ascii_alphanumeric() || unit == '_')
        {
            return Err(format!(
                "(property): expected a name of letters, digits and underscores | received: {name}"
            ));
        }
        let query = format!("SELECT `Value` FROM `Property` WHERE `Property`='{name}'");
        Ok(rows(*self.0, &query, 1)?.into_iter().flatten().next())
    }
}

/// The table of actions an installation runs through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sequence {
    /// With a window.
    Ui,
    /// Without one.
    Execute,
}

impl Sequence {
    /// The table's name.
    pub fn table(self) -> &'static str {
        match self {
            Self::Ui => "InstallUISequence",
            Self::Execute => "InstallExecuteSequence",
        }
    }
}

/// The sentence the package at `path` refuses an older version with, for a
/// user whose regional format has the language `language` (an LCID).
///
/// The package is opened without looking at what is installed, and the
/// actions that pick the sentence run as `sequence` would run them. Nothing
/// is installed.
pub fn downgrade_refusal(path: &Path, language: u32, sequence: Sequence) -> Result<String, String> {
    // SAFETY: a call by value that only changes this process.
    unsafe { MsiSetInternalUI(INSTALLUILEVEL_NONE, None) };
    let mut session = MSIHANDLE::default();
    // SAFETY: the path outlives the call; `session` is a valid out-pointer.
    let code = unsafe {
        MsiOpenPackageExW(
            &HSTRING::from(path),
            MSIOPENPACKAGEFLAGS_IGNOREMACHINESTATE.0 as u32,
            &mut session,
        )
    };
    check(&format!("{} to open", path.display()), code)?;
    let session = owned(session);
    let value = HSTRING::from(language.to_string());
    // SAFETY: `session` is open; the strings outlive the call.
    let code = unsafe { MsiSetPropertyW(*session, windows::core::w!("UserLanguageID"), &value) };
    check("the language to be set", code)?;
    // SAFETY: `session` is open.
    let database = owned(unsafe { MsiGetActiveDatabase(*session) });
    let query = format!(
        "SELECT `Action`, `Condition` FROM `{}` WHERE `Sequence` < 100 AND `Sequence` > 0 ORDER BY `Sequence`",
        sequence.table()
    );
    for row in rows(*database, &query, 2)? {
        let (action, condition) = (&row[0], &row[1]);
        if !action.starts_with("DowngradeRefusal") {
            continue;
        }
        // SAFETY: `session` is open; the string outlives the call.
        let holds = unsafe { MsiEvaluateConditionW(*session, &HSTRING::from(condition)) };
        if holds == MSICONDITION_ERROR {
            return Err(format!(
                "({action}): expected a condition Windows Installer can read | received: {condition}"
            ));
        }
        // An action with no condition always runs.
        if holds != MSICONDITION_FALSE {
            // SAFETY: as above.
            let code = unsafe { MsiDoActionW(*session, &HSTRING::from(action)) };
            check(action, code)?;
        }
    }
    read_text("the sentence to be read", |buffer, length| {
        // SAFETY: `session` is open; `buffer` is writable for `*length` units.
        unsafe {
            MsiGetPropertyW(
                *session,
                windows::core::w!("DOWNGRADEREFUSAL"),
                Some(buffer),
                Some(length),
            )
        }
    })
}

/// Writes a database whose `Property` table holds `properties`.
#[cfg(test)]
pub fn write_property_package(path: &Path, properties: &[(&str, &str)]) {
    use windows::Win32::System::ApplicationInstallationAndServicing::{
        MSIDBOPEN_CREATE, MsiDatabaseCommit,
    };
    let mode = MSIDBOPEN_CREATE;
    let mut database = MSIHANDLE::default();
    // SAFETY: as in `Package::open`.
    let code = unsafe { MsiOpenDatabaseW(&HSTRING::from(path), mode, &mut database) };
    check("a new database", code).unwrap();
    let database = owned(database);
    let table = "CREATE TABLE `Property` (`Property` CHAR(72) NOT NULL, `Value` LONGCHAR NOT NULL LOCALIZABLE PRIMARY KEY `Property`)";
    let inserts = properties.iter().map(|(name, value)| {
        format!("INSERT INTO `Property` (`Property`, `Value`) VALUES ('{name}', '{value}')")
    });
    for query in std::iter::once(table.to_owned()).chain(inserts) {
        let mut view = MSIHANDLE::default();
        // SAFETY: as in `rows`.
        let code = unsafe { MsiDatabaseOpenViewW(*database, &HSTRING::from(&query), &mut view) };
        check(&query, code).unwrap();
        let view = owned(view);
        // SAFETY: as in `rows`.
        check(&query, unsafe { MsiViewExecute(*view, MSIHANDLE::default()) }).unwrap();
    }
    // SAFETY: `database` is open.
    check("the commit", unsafe { MsiDatabaseCommit(*database) }).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;

    #[test]
    fn properties_are_read_from_a_real_database() {
        let scratch = ScratchDir::create("msi-test").unwrap();
        let path = scratch.path().join("a [1].msi");
        let long = "x".repeat(1000);
        write_property_package(&path, &[("ProductVersion", "0.4.0"), ("Long", &long)]);
        let package = Package::open(&path).unwrap();
        assert_eq!(package.property("ProductVersion"), Ok(Some("0.4.0".to_owned())));
        assert_eq!(package.property("Long"), Ok(Some(long)));
        assert_eq!(package.property("UpgradeCode"), Ok(None));
        assert_eq!(
            package.property("x' OR '1'='1").unwrap_err(),
            "(property): expected a name of letters, digits and underscores | received: x' OR '1'='1"
        );
    }

    #[test]
    fn a_file_that_is_no_package_is_refused() {
        let scratch = ScratchDir::create("msi-test").unwrap();
        let path = scratch.path().join("text.msi");
        std::fs::write(&path, "plain text").unwrap();
        let message = Package::open(&path).err().unwrap();
        assert!(
            message.starts_with(&format!(
                "(Windows Installer): expected {} to open as a package to succeed | received: error ",
                path.display()
            )),
            "{message}"
        );
    }
}
