//! Per-user choices about the app itself: level, theme and hidden sensors.
//!
//! They live in a small TOML file under the user's local application data:
//! the signed-in user's, also when the app runs as an administrator who
//! elevated it for them ([`Store`]). Nothing in it affects the system, so the
//! app owns it without the service.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::{Deserialize, Serialize};
use syspilot_proto::update::CompanionTheme;
use syspilot_proto::win::{current_process_token, token_user_sid};
use syspilot_text::{Language, LanguageChoice, Text};

use crate::folder_checks::windows_volume_serial;
use crate::model::ViewLevel;
use crate::session_user::{SessionUser, WindowsSession};
use crate::user_folder::{CheckedFolder, open_checked_folder};

/// File name inside the app's local data directory. Uninstalling removes
/// it, so the service's side knows the name too.
const FILE_NAME: &str = syspilot_proto::APP_PREFERENCES_FILE;

/// Which colours the app uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    /// Whatever Windows is set to.
    #[default]
    System,
    /// Light.
    Light,
    /// Dark.
    Dark,
}

impl Theme {
    /// Every theme, in display order.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    /// Display name in `language`.
    pub fn label(self, language: Language) -> &'static str {
        match self {
            Self::System => language.pick(Text {
                en: "Use Windows setting",
                pt_br: "Usar configuração do Windows",
                es: "Usar la configuración de Windows",
                fr: "Utiliser le paramètre de Windows",
            }),
            Self::Light => {
                language.pick(Text { en: "Light", pt_br: "Claro", es: "Claro", fr: "Clair" })
            }
            Self::Dark => {
                language.pick(Text { en: "Dark", pt_br: "Escuro", es: "Oscuro", fr: "Sombre" })
            }
        }
    }

    /// The same choice, as the update companion is told it.
    pub fn for_companion(self) -> CompanionTheme {
        match self {
            Self::System => CompanionTheme::System,
            Self::Light => CompanionTheme::Light,
            Self::Dark => CompanionTheme::Dark,
        }
    }
}

/// The user's choices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct Preferences {
    /// How much of the product is shown.
    pub level: ViewLevel,
    /// Whether the user has read the note shown before the Advanced level
    /// is used for the first time.
    pub advanced_acknowledged: bool,
    /// Offer Realtime in the process priority menu.
    pub show_realtime: bool,
    /// Colours.
    pub theme: Theme,
    /// Display language choice (`system` follows Windows).
    pub language: LanguageChoice,
    /// Keys of the sensors the user hid from the Sensors page, e.g. a
    /// motherboard input nothing is connected to.
    pub hidden_sensors: BTreeSet<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            level: ViewLevel::Simple,
            advanced_acknowledged: false,
            show_realtime: false,
            theme: Theme::System,
            language: LanguageChoice::System,
            hidden_sensors: BTreeSet::new(),
        }
    }
}

/// Where the preferences of `instance_name` are stored, given the value of
/// `%LOCALAPPDATA%`.
pub fn file_in(local_app_data: &Path, instance_name: &str) -> PathBuf {
    local_app_data.join(instance_name).join(FILE_NAME)
}

/// Where the app keeps its preferences, and how it reads and writes them.
///
/// The preferences belong to the user signed in to the Windows session
/// (decision 70). Usually that is the account the app runs as, and the file is
/// the one in its `%LOCALAPPDATA%`. When Windows asked an administrator for
/// credentials to elevate the app for a standard user, the app runs as the
/// administrator in the standard user's session: then the file is the signed-in
/// user's, in their profile, reached through `user_folder.rs`'s checks. When a
/// check fails, reads and writes both use the running account's own file and
/// say nothing about it. When the checks pass and the write fails, that is an
/// error to show: a write that fell back would be read by nobody.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    /// The file in the running account's `%LOCALAPPDATA%`; `None` when
    /// Windows gave no such variable.
    own_file: Option<PathBuf>,
    /// The signed-in user, when that is another account than the running one.
    signed_in: Option<SignedIn>,
}

/// A user other than the running account, signed in to the session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SignedIn {
    /// Their profile folder, from the list Windows keeps (`C:\Users\name`).
    profile: PathBuf,
    /// Their SID, the owner every folder on the way must have (or SYSTEM or
    /// Administrators).
    user_sid: String,
    /// The instance whose preferences these are: the folder under
    /// `AppData\Local`.
    instance: String,
    /// Serial number of the volume the profile must be on.
    volume: u32,
}

impl Store {
    /// The store for `instance`, given the running account's own file, the SID
    /// of the running account and the session's answers. `volume` gives the
    /// serial number of the Windows volume and is asked for only when it is
    /// needed.
    ///
    /// Only a user who is signed in, different from the running account, and
    /// has a profile folder Windows lists as a plain path gets a file of their
    /// own. Everything else, including not knowing who runs the app, keeps the
    /// running account's file, as before. `None` when there is neither.
    pub fn choose(
        own_file: Option<PathBuf>,
        instance: &str,
        running_sid: Option<&str>,
        session: &impl SessionUser,
        volume: impl FnOnce() -> Option<u32>,
    ) -> Option<Self> {
        let signed_in = running_sid.and_then(|running| {
            let user_sid = session.signed_in_sid()?;
            if user_sid.eq_ignore_ascii_case(running) {
                return None;
            }
            let profile = session.profile_directory(&user_sid)?;
            Some(SignedIn { profile, user_sid, instance: instance.to_owned(), volume: volume()? })
        });
        (own_file.is_some() || signed_in.is_some()).then_some(Self { own_file, signed_in })
    }

    /// The running account's own file, if it has one.
    #[cfg(test)]
    pub fn own_file(&self) -> Option<&Path> {
        self.own_file.as_deref()
    }

    /// The store of the running process for `instance`.
    pub fn for_this_session(instance: &str) -> Option<Self> {
        let own_file =
            std::env::var_os("LOCALAPPDATA").map(|root| file_in(&PathBuf::from(root), instance));
        let running_sid = current_process_token().ok().and_then(|token| token_user_sid(&token));
        Self::choose(own_file, instance, running_sid.as_deref(), &WindowsSession, || {
            windows_volume_serial().ok()
        })
    }

    /// Reads the preferences, with the defaults for what isn't there (see
    /// [`load`]). Which file is read follows [`Store::save`]'s rule: the
    /// signed-in user's when their folder passes the checks, even if it has no
    /// file yet or the file can't be read (the defaults then), and the
    /// running account's otherwise.
    pub fn load(&self) -> Preferences {
        if let Some(user) = &self.signed_in
            && let Ok(folder) = user.folder(false)
        {
            let text = folder.read(FILE_NAME).ok().flatten();
            return text.map(|text| parse(&text)).unwrap_or_default();
        }
        self.own_file.as_deref().map(load).unwrap_or_default()
    }

    /// Writes the preferences where [`Store::load`] reads them.
    ///
    /// Both choose the file the same way, by whether the signed-in user's
    /// folder passes the checks (the same walk, without making the last
    /// folder). If it does not, the running account's file is the one. If it
    /// does, the user's file is, and a write that fails there is an error the
    /// caller shows: falling back to the running account's file instead would
    /// keep the choice where the next `load` doesn't look, and lose it.
    pub fn save(&self, preferences: &Preferences) -> io::Result<()> {
        if let Some(user) = &self.signed_in
            && user.folder(false).is_ok()
        {
            return user.write(&to_text(preferences)?);
        }
        match &self.own_file {
            Some(file) => save(file, preferences),
            None => Ok(()),
        }
    }
}

impl SignedIn {
    /// The user's preferences folder, checked and held open.
    fn folder(&self, create: bool) -> io::Result<CheckedFolder> {
        open_checked_folder(
            &self.profile,
            &["AppData", "Local", &self.instance],
            &self.user_sid,
            self.volume,
            create,
        )
    }

    /// Replaces the user's file, making their folder first when it isn't there.
    fn write(&self, text: &str) -> io::Result<()> {
        let sibling = sibling_of(Path::new(FILE_NAME), std::process::id());
        let sibling = sibling.to_string_lossy();
        self.folder(true)?.replace(FILE_NAME, &sibling, text)
    }
}

/// Reads the preferences. A missing or unreadable file gives the defaults:
/// losing them costs the user two clicks, so it is not worth an error.
pub fn load(file: &Path) -> Preferences {
    fs::read_to_string(file).map(|text| parse(&text)).unwrap_or_default()
}

/// Reads each key on its own: one that is missing, has the wrong type or
/// holds a value this version doesn't know (`level = "Advanced"`, a theme
/// from a newer version) takes its default and leaves the others alone.
/// Without that, the next [`save`] would replace the whole file with
/// defaults. Text that is not TOML at all gives the defaults, and keys this
/// version doesn't know are ignored.
fn parse(text: &str) -> Preferences {
    let table: toml::Table = text.parse().unwrap_or_default();
    let defaults = Preferences::default();
    Preferences {
        level: field(&table, "level").unwrap_or(defaults.level),
        show_realtime: field(&table, "show-realtime").unwrap_or_default(),
        advanced_acknowledged: field(&table, "advanced-acknowledged")
            .unwrap_or(defaults.advanced_acknowledged),
        theme: field(&table, "theme").unwrap_or(defaults.theme),
        language: field(&table, "language").unwrap_or(defaults.language),
        hidden_sensors: field(&table, "hidden-sensors").unwrap_or(defaults.hidden_sensors),
    }
}

/// The value under `key`, or `None` when it is missing or not a `T`.
fn field<T: serde::de::DeserializeOwned>(table: &toml::Table, key: &str) -> Option<T> {
    table.get(key)?.clone().try_into().ok()
}

/// Writes the preferences, creating the directory if needed.
///
/// The text goes to a sibling file that is then renamed over `file`, so a
/// full disk or a crash in the middle of the write leaves the old
/// preferences, not half of the new ones (which [`load`] would read as the
/// defaults).
pub fn save(file: &Path, preferences: &Preferences) -> io::Result<()> {
    if let Some(directory) = file.parent() {
        fs::create_dir_all(directory)?;
    }
    let text = to_text(preferences)?;
    let sibling = sibling_of(file, std::process::id());
    let written = fs::write(&sibling, text).and_then(|()| fs::rename(&sibling, file));
    if written.is_err() {
        // Nothing to do if it can't be removed either.
        let _ = fs::remove_file(&sibling);
    }
    written
}

/// The text of the preferences file.
fn to_text(preferences: &Preferences) -> io::Result<String> {
    toml::to_string(preferences).map_err(io::Error::other)
}

/// The file a save by the process `id` writes before it renames it over
/// `file`. Two windows of one instance may save at the same moment: with one
/// name for both, the first rename would put a file the other still writes
/// to in place of the preferences.
fn sibling_of(file: &Path, id: u32) -> PathBuf {
    file.with_extension(format!("{id}.tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::{
        ProfileScratch, ScratchDirectory, can_make_administrator_owned_folders, make_hard_link,
        make_junction, own_sid,
    };
    use crate::session_user::FakeSessionUser;

    /// The administrator who elevated the app: another account than the one
    /// signed in. Nothing is looked up under this SID.
    const ADMINISTRATOR_SID: &str = "S-1-5-21-9000000001-9000000002-9000000003-500";
    /// A user the folders of a scratch profile don't belong to.
    const STRANGER_SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-1001";

    /// A session where `user` is signed in and Windows lists `profile` as
    /// their profile folder.
    fn session_of(user: &str, profile: &Path) -> FakeSessionUser {
        FakeSessionUser {
            signed_in: Some(user.to_owned()),
            profiles: [(user.to_owned(), profile.to_path_buf())].into(),
        }
    }

    /// The store of an app run by the administrator in the session of `user`,
    /// whose profile folder is the scratch one, with the administrator's own
    /// file at `own_file`. The scratch folders belong to the account running
    /// the tests, so that is who has to be signed in for them to pass.
    fn elevated_store(profile: &ProfileScratch, user: &str, own_file: &Path) -> Store {
        let session = session_of(user, &profile.root);
        Store::choose(
            Some(own_file.to_path_buf()),
            ProfileScratch::INSTANCE,
            Some(ADMINISTRATOR_SID),
            &session,
            || Some(profile.volume),
        )
        .expect("(elevated store): expected one")
    }

    fn dark() -> Preferences {
        Preferences { theme: Theme::Dark, ..Preferences::default() }
    }

    /// The same user's preferences as the standard user's own app reads them:
    /// their `%LOCALAPPDATA%` is the scratch profile's `AppData\Local`.
    fn users_own_store(profile: &ProfileScratch) -> Store {
        let file = file_in(&profile.local(), ProfileScratch::INSTANCE);
        let session = session_of(&own_sid(), &profile.root);
        Store::choose(Some(file), ProfileScratch::INSTANCE, Some(&own_sid()), &session, || {
            Some(profile.volume)
        })
        .expect("(the user's own store): expected one")
    }

    #[test]
    fn the_signed_in_user_is_used_only_when_another_account_runs_the_app() {
        let own_file = PathBuf::from(r"C:\Users\admin\AppData\Local\SysPilot\app.toml");
        let profile = PathBuf::from(r"C:\Users\alice");
        let user = "S-1-5-21-1-2-3-1001";
        let choose = |running: Option<&str>, session: &FakeSessionUser, volume: Option<u32>| {
            Store::choose(Some(own_file.clone()), "SysPilot", running, session, || volume)
        };
        let signed_in = |store: Option<Store>| store.and_then(|store| store.signed_in);

        // Another account runs the app: the user's profile is the place.
        let elevated =
            signed_in(choose(Some(ADMINISTRATOR_SID), &session_of(user, &profile), Some(7)));
        assert_eq!(
            elevated,
            Some(SignedIn {
                profile: profile.clone(),
                user_sid: user.to_owned(),
                instance: "SysPilot".to_owned(),
                volume: 7,
            }),
            "(administrator in the standard user's session)"
        );
        // The same account, whatever the case of the SID text: as before.
        assert_eq!(signed_in(choose(Some(user), &session_of(user, &profile), Some(7))), None);
        let lowercase = user.to_ascii_lowercase();
        assert_eq!(
            signed_in(choose(Some(&lowercase), &session_of(user, &profile), Some(7))),
            None,
            "(same account, other case)"
        );
    }

    #[test]
    fn what_the_session_cannot_tell_keeps_the_running_accounts_file() {
        let own_file = PathBuf::from(r"C:\Users\admin\AppData\Local\SysPilot\app.toml");
        let profile = PathBuf::from(r"C:\Users\alice");
        let user = "S-1-5-21-1-2-3-1001";
        let cases = [
            ("nobody signed in", Some(ADMINISTRATOR_SID), FakeSessionUser::default(), Some(7)),
            (
                "no profile listed",
                Some(ADMINISTRATOR_SID),
                FakeSessionUser { signed_in: Some(user.to_owned()), ..FakeSessionUser::default() },
                Some(7),
            ),
            ("the running account unknown", None, session_of(user, &profile), Some(7)),
            (
                "the Windows volume unknown",
                Some(ADMINISTRATOR_SID),
                session_of(user, &profile),
                None,
            ),
        ];
        for (what, running, session, volume) in cases {
            let store =
                Store::choose(Some(own_file.clone()), "SysPilot", running, &session, || volume);
            assert_eq!(
                store,
                Some(Store { own_file: Some(own_file.clone()), signed_in: None }),
                "({what}): expected the running account's file only"
            );
        }
    }

    #[test]
    fn there_is_no_store_when_there_is_nowhere_to_keep_one() {
        let session = FakeSessionUser::default();
        assert_eq!(
            Store::choose(None, "SysPilot", Some(ADMINISTRATOR_SID), &session, || Some(7)),
            None,
            "(no LOCALAPPDATA, nobody signed in)"
        );
        // The user's folder is enough without the running account's.
        let profile = PathBuf::from(r"C:\Users\alice");
        let session = session_of("S-1-5-21-1-2-3-1001", &profile);
        let store = Store::choose(None, "SysPilot", Some(ADMINISTRATOR_SID), &session, || Some(7));
        assert_eq!(store.map(|store| store.signed_in.is_some()), Some(true));
    }

    /// The case of the issue: a standard user's choices were saved by their
    /// own app, and the administrator's elevated copy neither read them nor
    /// left its own where the next start would find them.
    #[test]
    fn the_elevated_app_reads_and_saves_the_signed_in_users_preferences() {
        let profile = ProfileScratch::new("shared");
        fs::create_dir(profile.instance()).unwrap();
        let administrator_file = profile.beside().join("administrator").join("app.toml");

        // The user's own app, unelevated, chooses the dark theme.
        users_own_store(&profile).save(&dark()).unwrap();

        // The administrator's elevated copy, in the same session, reads it.
        let elevated = elevated_store(&profile, &own_sid(), &administrator_file);
        assert_eq!(elevated.load(), dark(), "(elevated app: preferences at start)");

        // What it saves lands in the user's file and not in its own...
        let advanced =
            Preferences { level: ViewLevel::Advanced, advanced_acknowledged: true, ..dark() };
        elevated.save(&advanced).unwrap();
        assert!(!administrator_file.exists(), "(administrator's file): expected nothing written");
        // ...so the user's next start sees it.
        assert_eq!(
            users_own_store(&profile).load(),
            advanced,
            "(user's app: preferences at start)"
        );
    }

    #[test]
    fn the_signed_in_users_folder_is_made_when_it_is_not_there_by_an_elevated_app_only() {
        let profile = ProfileScratch::new("created");
        let administrator_file = profile.beside().join("administrator").join("app.toml");
        let elevated = elevated_store(&profile, &own_sid(), &administrator_file);

        // Nothing yet: the defaults, and not the administrator's file.
        fs::create_dir_all(administrator_file.parent().unwrap()).unwrap();
        save(&administrator_file, &dark()).unwrap();
        assert_eq!(elevated.load(), Preferences::default(), "(user with no file yet)");

        let saved = elevated.save(&dark());
        if can_make_administrator_owned_folders() {
            saved.unwrap();
            assert!(
                profile.instance().join(FILE_NAME).is_file(),
                "(user's preferences file): expected it made in their profile"
            );
            assert_eq!(elevated.load(), dark());
        } else {
            // The folder can't be made without elevation; that is an error to
            // show and not a fallback that load would never read.
            assert!(
                saved.is_err() && !profile.instance().exists(),
                "(not elevated): expected the save refused and no folder made | received: {saved:?}"
            );
            assert_eq!(elevated.load(), Preferences::default(), "(load after the refused save)");
        }
    }

    /// A junction where the user's folder should be sends the elevated app's
    /// write to wherever it points. The store refuses it and keeps to its own
    /// file, for the read and for the write, and nothing lands at the target.
    #[test]
    fn a_junction_in_the_users_profile_sends_both_ways_to_the_running_accounts_file() {
        let profile = ProfileScratch::new("junction");
        let target = profile.beside().join("target");
        profile.make_owned(&target);
        make_junction(&profile.instance(), &target);
        let administrator_file = profile.beside().join("administrator").join("app.toml");
        let elevated = elevated_store(&profile, &own_sid(), &administrator_file);

        elevated.save(&dark()).unwrap();

        assert_eq!(
            fs::read_dir(&target).unwrap().count(),
            0,
            "(junction target): expected it empty"
        );
        assert_eq!(load(&administrator_file), dark(), "(administrator's file): expected the save");
        assert_eq!(elevated.load(), dark(), "(load after the refused folder)");
    }

    #[test]
    fn a_profile_whose_folders_another_account_owns_is_not_used() {
        let profile = ProfileScratch::new("foreign-owner");
        fs::create_dir(profile.instance()).unwrap();
        let administrator_file = profile.beside().join("administrator").join("app.toml");
        // The scratch folders belong to the account running the tests, and
        // the session says someone else is signed in.
        let elevated = elevated_store(&profile, STRANGER_SID, &administrator_file);

        elevated.save(&dark()).unwrap();

        assert!(
            !profile.instance().join(FILE_NAME).exists(),
            "(folder owned by another account): expected nothing written in it"
        );
        assert_eq!(load(&administrator_file), dark());
    }

    /// The folder passes the checks and the write still fails: a folder with
    /// something in it stands where the temporary file goes. The save used to
    /// fall back to the administrator's file, which the next load, reading the
    /// user's, never looked at: the choice was lost without a word.
    #[test]
    fn a_save_the_users_folder_refuses_is_an_error_and_the_next_load_sees_the_old_file() {
        let profile = ProfileScratch::new("save-fails");
        fs::create_dir(profile.instance()).unwrap();
        let administrator_file = profile.beside().join("administrator").join("app.toml");
        let elevated = elevated_store(&profile, &own_sid(), &administrator_file);
        elevated.save(&dark()).unwrap();
        let blocker = profile.instance().join(sibling_of(Path::new(FILE_NAME), std::process::id()));
        fs::create_dir(&blocker).unwrap();
        fs::write(blocker.join("inside"), "x").unwrap();

        let advanced = Preferences { level: ViewLevel::Advanced, ..dark() };
        let outcome = elevated.save(&advanced);

        assert!(
            outcome.is_err(),
            "(save with the user's temporary file blocked): expected an error | received: {outcome:?}"
        );
        assert!(
            !administrator_file.exists(),
            "(administrator's file): expected nothing written, as the next load wouldn't read it"
        );
        // A new store, as the next start makes one, and the same one.
        let next = elevated_store(&profile, &own_sid(), &administrator_file);
        for (label, store) in [("same store", &elevated), ("next start", &next)] {
            assert_eq!(store.load(), dark(), "(load by the {label}): expected the old file");
        }
    }

    /// Load and save pick one file, both when the user's folder is used and
    /// when it is refused (here, by its owner): what a save leaves is what the
    /// next load reads, whichever of the two came first.
    #[test]
    fn a_load_then_a_save_then_a_load_read_the_same_file() {
        for (what, signed_in) in
            [("user's folder used", own_sid()), ("refused", STRANGER_SID.into())]
        {
            let profile = ProfileScratch::new(&format!("order-{}", what.len()));
            fs::create_dir(profile.instance()).unwrap();
            let administrator_file = profile.beside().join("administrator").join("app.toml");
            let elevated = elevated_store(&profile, &signed_in, &administrator_file);

            assert_eq!(elevated.load(), Preferences::default(), "({what}): load before any save");
            elevated.save(&dark()).unwrap();
            assert_eq!(elevated.load(), dark(), "({what}): load after the save");
            let restarted = elevated_store(&profile, &signed_in, &administrator_file);
            assert_eq!(restarted.load(), dark(), "({what}): load by the next start");
        }
    }

    #[test]
    fn a_profile_on_another_volume_than_windows_is_not_used() {
        let profile = ProfileScratch::new("other-volume");
        fs::create_dir(profile.instance()).unwrap();
        let administrator_file = profile.beside().join("administrator").join("app.toml");
        let session = session_of(&own_sid(), &profile.root);
        let elevated = Store::choose(
            Some(administrator_file.clone()),
            ProfileScratch::INSTANCE,
            Some(ADMINISTRATOR_SID),
            &session,
            || Some(profile.volume ^ 1),
        )
        .unwrap();

        elevated.save(&dark()).unwrap();

        assert!(!profile.instance().join(FILE_NAME).exists(), "(folder on another volume)");
        assert_eq!(load(&administrator_file), dark());
    }

    /// A user who owns the folder can make the temporary file's name a hard
    /// link to something the elevated app can write. The save replaces the
    /// name, and doesn't write through it.
    #[test]
    fn a_hard_link_at_the_temporary_files_name_is_not_written_through() {
        let profile = ProfileScratch::new("hard-link-store");
        fs::create_dir(profile.instance()).unwrap();
        let victim = profile.beside().join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        let sibling = sibling_of(Path::new(FILE_NAME), std::process::id());
        make_hard_link(&profile.instance().join(sibling.file_name().unwrap()), &victim);
        let administrator_file = profile.beside().join("administrator").join("app.toml");
        let elevated = elevated_store(&profile, &own_sid(), &administrator_file);

        elevated.save(&dark()).unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched", "(hard-linked file)");
        assert_eq!(elevated.load(), dark());
    }

    #[test]
    fn the_account_that_is_signed_in_keeps_its_own_file_as_before() {
        let profile = ProfileScratch::new("same-account");
        fs::create_dir(profile.instance()).unwrap();
        let store = users_own_store(&profile);
        assert_eq!(store.signed_in, None, "(running account is the signed-in user)");

        store.save(&dark()).unwrap();
        assert_eq!(load(&file_in(&profile.local(), ProfileScratch::INSTANCE)), dark());
        assert_eq!(store.load(), dark());
    }

    #[test]
    fn each_process_writes_to_a_sibling_file_of_its_own() {
        let file = Path::new(r"C:\Data\app.toml");
        assert_eq!(sibling_of(file, 7), Path::new(r"C:\Data\app.7.tmp"));
        assert_ne!(sibling_of(file, 7), sibling_of(file, 8), "(two processes)");
    }

    #[test]
    fn the_companion_is_told_the_theme_the_app_uses() {
        assert_eq!(Theme::System.for_companion(), CompanionTheme::System);
        assert_eq!(Theme::Light.for_companion(), CompanionTheme::Light);
        assert_eq!(Theme::Dark.for_companion(), CompanionTheme::Dark);
    }

    #[test]
    fn preferences_survive_a_save_and_load() {
        let scratch = ScratchDirectory::new("round-trip");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        assert!(file.ends_with(r"SysPilot-Test.ui\app.toml"), "{file:?}");

        let chosen = chosen();
        save(&file, &chosen).unwrap();
        assert_eq!(load(&file), chosen);
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(
            text,
            "level = \"advanced\"\nadvanced-acknowledged = true\nshow-realtime = false\ntheme = \"dark\"\n\
             language = \"pt-br\"\nhidden-sensors = [\"board.temp.auxtin1\"]\n",
            "(saved file): expected every key, in kebab-case"
        );
    }

    #[test]
    fn a_save_that_fails_leaves_the_old_preferences_in_place() {
        let scratch = ScratchDirectory::new("failed-save");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        let before = Preferences { theme: Theme::Light, ..Preferences::default() };
        save(&file, &before).unwrap();
        // A folder where the sibling file would go makes the write fail
        // before the old file is touched. A save that writes to the file
        // itself doesn't need the sibling and so goes through.
        fs::create_dir(sibling_of(&file, std::process::id())).unwrap();

        let after = Preferences { theme: Theme::Dark, ..Preferences::default() };
        // Windows refuses to open a directory for writing: access denied.
        let outcome = save(&file, &after).map_err(|error| error.kind());
        assert_eq!(
            outcome,
            Err(io::ErrorKind::PermissionDenied),
            "(save with the sibling file blocked): expected access denied"
        );
        assert_eq!(
            load(&file),
            before,
            "(preferences after the failed save): expected the old ones"
        );
    }

    #[test]
    fn a_save_leaves_no_sibling_file_behind() {
        let scratch = ScratchDirectory::new("no-sibling");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        save(&file, &Preferences::default()).unwrap();
        save(&file, &Preferences { theme: Theme::Dark, ..Preferences::default() }).unwrap();
        let names: Vec<_> = fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            [std::ffi::OsString::from(FILE_NAME)],
            "(files in the preferences folder): expected only the preferences"
        );
    }

    #[test]
    fn a_file_from_before_hidden_sensors_hides_nothing() {
        let scratch = ScratchDirectory::new("older");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "level = \"advanced\"\ntheme = \"dark\"\n").unwrap();
        let loaded = load(&file);
        assert_eq!(loaded.level, ViewLevel::Advanced, "(older file): expected its level kept");
        assert!(loaded.hidden_sensors.is_empty(), "{:?}", loaded.hidden_sensors);
    }

    #[test]
    fn missing_or_damaged_file_gives_the_defaults() {
        let scratch = ScratchDirectory::new("damaged");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        assert_eq!(load(&file), Preferences::default());

        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "level = 7\n").unwrap();
        assert_eq!(load(&file), Preferences::default());
        assert_eq!(Preferences::default().level, ViewLevel::Simple);
    }

    /// Every key set to a non-default value.
    fn chosen() -> Preferences {
        Preferences {
            level: ViewLevel::Advanced,
            advanced_acknowledged: true,
            show_realtime: false,
            theme: Theme::Dark,
            language: LanguageChoice::PortugueseBrazil,
            hidden_sensors: BTreeSet::from(["board.temp.auxtin1".to_owned()]),
        }
    }

    #[test]
    fn realtime_is_opt_in_and_survives_restart() {
        assert!(!parse("").show_realtime);
        let saved = Preferences { show_realtime: true, ..Default::default() };
        assert_eq!(parse(&to_text(&saved).unwrap()), saved);
    }

    #[test]
    fn every_language_choice_reads_back_as_saved() {
        for choice in LanguageChoice::ALL {
            let saved = Preferences { language: choice, ..chosen() };
            let text = to_text(&saved).unwrap();
            assert_eq!(
                parse(&text).language,
                choice,
                "(language): expected the saved choice to read back | file:\n{text}"
            );
        }
    }

    #[test]
    fn one_unreadable_key_leaves_the_others_as_the_user_chose_them() {
        let all_valid = [
            ("level", "\"advanced\""),
            ("advanced-acknowledged", "true"),
            ("theme", "\"dark\""),
            ("language", "\"pt-br\""),
            ("hidden-sensors", "[\"board.temp.auxtin1\"]"),
        ];
        let defaults = Preferences::default();
        // Each key in turn holds a value of the wrong shape or one this
        // version doesn't know.
        let bad = [
            ("level", "\"Advanced\""),
            ("level", "7"),
            ("advanced-acknowledged", "\"yes\""),
            ("theme", "\"sepia\""),
            ("theme", "[1]"),
            ("language", "\"de\""),
            ("language", "7"),
            ("hidden-sensors", "\"board.temp.auxtin1\""),
            ("hidden-sensors", "[1, 2]"),
        ];
        for (broken_key, broken_value) in bad {
            let text: String = all_valid
                .iter()
                .map(|&(key, value)| {
                    let value = if key == broken_key { broken_value } else { value };
                    format!("{key} = {value}\n")
                })
                .collect();
            let mut expected = chosen();
            match broken_key {
                "level" => expected.level = defaults.level,
                "advanced-acknowledged" => {
                    expected.advanced_acknowledged = defaults.advanced_acknowledged;
                }
                "theme" => expected.theme = defaults.theme,
                "language" => expected.language = defaults.language,
                _ => expected.hidden_sensors = defaults.hidden_sensors.clone(),
            }
            assert_eq!(
                parse(&text),
                expected,
                "({broken_key} = {broken_value}): expected only that key to take its default | file:\n{text}"
            );
        }
    }

    #[test]
    fn a_save_after_a_partly_unreadable_file_writes_the_kept_values() {
        let scratch = ScratchDirectory::new("partial");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            "level = \"Advanced\"\nadvanced-acknowledged = true\n\
             theme = \"dark\"\nlanguage = \"pt-br\"\nhidden-sensors = [\"board.temp.auxtin1\"]\n",
        )
        .unwrap();

        let loaded = load(&file);
        save(&file, &loaded).unwrap();
        let reloaded = load(&file);
        assert_eq!(
            reloaded,
            Preferences { level: ViewLevel::Simple, ..chosen() },
            "(preferences after load and save): expected the readable keys kept"
        );
    }

    #[test]
    fn text_that_is_not_toml_gives_the_defaults() {
        assert_eq!(parse("level = = advanced ["), Preferences::default());
        assert_eq!(parse(""), Preferences::default());
    }

    #[test]
    fn unknown_keys_do_not_stop_the_known_ones_from_being_read() {
        assert_eq!(
            parse("something-new = { a = 1 }\nlevel = \"advanced\"\nfuture = [1, 2]\n").level,
            ViewLevel::Advanced
        );
    }

    #[test]
    fn unknown_keys_from_a_newer_version_are_ignored() {
        let scratch = ScratchDirectory::new("newer");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "theme = \"light\"\nsomething-new = true\n").unwrap();
        assert_eq!(load(&file).theme, Theme::Light);
    }
}
