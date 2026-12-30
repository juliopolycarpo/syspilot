//! Captures every page of the app in demo mode, for the visual review
//! (docs/ui-review.md). Nothing on the system is changed: the demo has no
//! service behind it.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::window::{capture, wait_for_main_window};

/// Every page, in the order of the app's menu.
pub const PAGES: [&str; 18] = [
    "home",
    "performance",
    "power",
    "time-and-language",
    "privacy",
    "security",
    "windows-update",
    "reliability",
    "look-and-feel",
    "edge",
    "processes",
    "sensors",
    "fans",
    "tuning",
    "system",
    "custom-actions",
    "history",
    "settings",
];

/// The pages that only exist at the Advanced level.
const ADVANCED_ONLY: [&str; 4] = ["fans", "tuning", "custom-actions", "history"];

/// How long a window may take to appear.
pub const WINDOW_LIMIT: Duration = Duration::from_secs(20);

/// What to capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub pages: Vec<String>,
    pub levels: Vec<String>,
    pub themes: Vec<String>,
    /// The demo's scenario.
    pub scenario: String,
    /// The app's language, or the system's when `None`.
    pub language: Option<String>,
    /// The cargo profile whose build is captured.
    pub profile: String,
    /// How long the page may settle before the capture.
    pub settle: Duration,
}

/// One capture.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shot {
    /// The app's arguments.
    arguments: Vec<String>,
    /// The file's name.
    file: String,
}

fn shots(options: &Options) -> Vec<Shot> {
    let mut shots = Vec::new();
    for theme in &options.themes {
        for level in &options.levels {
            for page in &options.pages {
                if level == "simple" && ADVANCED_ONLY.contains(&page.as_str()) {
                    continue;
                }
                let mut arguments: Vec<String> = [
                    "--demo",
                    &options.scenario,
                    "--page",
                    page,
                    "--level",
                    level,
                    "--theme",
                    theme,
                ]
                .map(str::to_owned)
                .to_vec();
                if let Some(language) = &options.language {
                    arguments.extend(["--language".to_owned(), language.clone()]);
                }
                let file = format!("{}-{theme}-{level}-{page}.png", options.scenario);
                shots.push(Shot { arguments, file });
            }
        }
    }
    shots
}

/// The app, ended on drop.
struct RunningApp(Child);

impl Drop for RunningApp {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Captures what `options` asks for into `target\ui-shots`.
pub fn capture_pages(repository: &Path, options: &Options) -> Result<(), String> {
    let app = repository
        .join(r"target\x86_64-pc-windows-msvc")
        .join(&options.profile)
        .join("syspilot.exe");
    if !app.is_file() {
        return Err(format!(
            "(app): expected a built app at {} | received: nothing. Run cargo build -p syspilot-ui first",
            app.display()
        ));
    }
    for shot in shots(options) {
        let child = Command::new(&app)
            .args(&shot.arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("(app): cannot start {}: {error}", app.display()))?;
        let running = RunningApp(child);
        // The settling time counts from the window, not from the start of the
        // process: a slow start would eat it.
        let window = wait_for_main_window(running.0.id(), WINDOW_LIMIT)?;
        thread::sleep(options.settle);
        capture_to(window, &repository.join(r"target\ui-shots").join(&shot.file))?;
    }
    Ok(())
}

fn capture_to(window: windows::Win32::Foundation::HWND, path: &Path) -> Result<(), String> {
    let (width, height) = capture(window, path)?;
    println!("{} ({width}x{height})", path.display());
    Ok(())
}

/// Captures the SysPilot window of a process.
pub fn capture_window(process_id: u32, path: &Path, limit: Duration) -> Result<(), String> {
    capture_to(wait_for_main_window(process_id, limit)?, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;

    fn options(pages: &[&str]) -> Options {
        let list = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect();
        Options {
            pages: list(pages),
            levels: list(&["simple", "advanced"]),
            themes: list(&["dark"]),
            scenario: "healthy".to_owned(),
            language: None,
            profile: "debug".to_owned(),
            settle: Duration::ZERO,
        }
    }

    #[test]
    fn advanced_pages_have_no_simple_capture() {
        let files: Vec<String> =
            shots(&options(&["home", "fans"])).into_iter().map(|shot| shot.file).collect();
        assert_eq!(
            files,
            [
                "healthy-dark-simple-home.png",
                "healthy-dark-advanced-home.png",
                "healthy-dark-advanced-fans.png"
            ]
        );
    }

    #[test]
    fn the_app_gets_the_page_and_a_language_only_when_asked() {
        let mut options = options(&["home"]);
        let plain = shots(&options).remove(0).arguments.join(" ");
        assert_eq!(plain, "--demo healthy --page home --level simple --theme dark");
        options.language = Some("pt-br".to_owned());
        let translated = shots(&options).remove(0).arguments.join(" ");
        assert_eq!(translated, format!("{plain} --language pt-br"));
    }

    #[test]
    fn an_app_that_is_not_built_is_named() {
        let scratch = ScratchDir::create("shots-test").unwrap();
        let app = scratch.path().join(r"target\x86_64-pc-windows-msvc\debug\syspilot.exe");
        assert_eq!(
            capture_pages(scratch.path(), &options(&["home"])).unwrap_err(),
            format!(
                "(app): expected a built app at {} | received: nothing. Run cargo build -p syspilot-ui first",
                app.display()
            )
        );
    }
}
