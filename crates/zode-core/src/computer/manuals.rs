//! Per-app instruction manuals for computer-use (computer-use.md §3, M2).
//!
//! `computer_read app_state` attaches a short markdown manual for the
//! resolved app when one exists, mirroring Codex's `AppInstructions/*.md`:
//!
//! 1. a user/community file `<manuals-dir>/<App>.md` — wins over built-ins
//!    (`~/.zode/computer-instructions/` by default);
//! 2. a built-in manual for well-known apps (Finder / Safari / System
//!    Settings).
//!
//! Manuals are static guidance, not observed data: they never carry AX
//! output, so they bypass the untrusted-observation wrapping that
//! `outline.rs` applies to `app_state` output. Sizes are capped so a
//! manual can never blow the model context.

use std::path::{Path, PathBuf};

/// Directory name under the zode config dir that holds user manuals.
pub const MANUALS_DIR_NAME: &str = "computer-instructions";

/// Manuals larger than this are skipped entirely (context bound).
pub const MAX_MANUAL_BYTES: u64 = 32 * 1024;

/// Resolves the user manuals directory under `config_dir`.
pub fn manuals_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(MANUALS_DIR_NAME)
}

/// Normalizes an app name for manual lookup: trims, lowercases, and
/// rejects anything that could escape the manuals directory (path
/// separators, dotfiles, control characters). `None` means "no manual
/// lookup for this name" — the caller then simply skips the section.
pub fn sanitize_app_name(app: &str) -> Option<String> {
    let app = app.trim();
    if app.is_empty() || app == "." || app == ".." {
        return None;
    }
    if app.bytes().any(|b| b == 0 || b.is_ascii_control()) {
        return None;
    }
    if app.contains('/') || app.contains('\\') || app.starts_with('.') {
        return None;
    }
    Some(app.to_ascii_lowercase())
}

/// Loads the manual for `app`: user file first (exact filename, then a
/// case-insensitive scan), then the built-in. `None` when neither exists
/// or the file is unreadable/non-UTF-8/oversized.
pub fn load_manual(manuals_dir: &Path, app: &str) -> Option<String> {
    let key = sanitize_app_name(app)?;
    if let Some(manual) = load_user_manual(manuals_dir, &key) {
        return Some(manual);
    }
    builtin_manual(&key).map(str::to_owned)
}

fn load_user_manual(manuals_dir: &Path, key: &str) -> Option<String> {
    let exact = manuals_dir.join(format!("{key}.md"));
    let file = if exact.is_file() {
        exact
    } else {
        // Case-insensitive fallback: the user wrote `Finder.md` and the
        // agent asked about `finder`. Bounded by the directory listing.
        let entries = std::fs::read_dir(manuals_dir).ok()?;
        entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("md"))
            .find(|path| {
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| stem.eq_ignore_ascii_case(key))
            })?
    };
    let metadata = std::fs::metadata(&file).ok()?;
    if metadata.len() > MAX_MANUAL_BYTES {
        return None;
    }
    let bytes = std::fs::read(&file).ok()?;
    String::from_utf8(bytes).ok()
}

/// Built-in manuals for well-known apps (computer-use.md §3). Content is
/// concise operational guidance aimed at AX-based automation; keep each
/// entry short so the per-app context cost stays trivial.
fn builtin_manual(key: &str) -> Option<&'static str> {
    match key {
        "finder" => Some(FINDER_MANUAL),
        "safari" => Some(SAFARI_MANUAL),
        "system settings" | "系统设置" => Some(SYSTEM_SETTINGS_MANUAL),
        _ => None,
    }
}
const FINDER_MANUAL: &str = r#"# Finder

- The sidebar lists Favorites and Locations; use `Cmd+Shift+G` to jump to
  any path, `Cmd+Shift+H` for Home.
- Toolbar buttons: back/forward, view mode (icon/list/column/gallery),
  Arrange, Share, Tags, Search.
- Open a file with its default app: double-click or select + `Cmd+O`.
- Rename: select the item and press Return.
- New window: `Cmd+N`; new folder in the current window: `Cmd+Shift+N`.
- Show/hide hidden files: `Cmd+Shift+.` (the accessibility tree only
  exposes visible items otherwise).
- Context menu (right-click / Control-click) is the reliable place for
  Copy/Move/Get Info/Quick Look.
- Preview before opening: Space (Quick Look).
- After any action, call `computer_read app_state` again to verify — the
  window list and sidebar reflect the current view state.
"#;

const SAFARI_MANUAL: &str = r#"# Safari

- Address/search bar: `Cmd+L`, type a URL or query, Return to go.
- New tab: `Cmd+T`; close tab: `Cmd+W`; reopen last closed: `Cmd+Shift+T`.
- Reload: `Cmd+R`; force reload: `Cmd+Option+R`.
- Downloads: `Cmd+Option+L` opens the Downloads window.
- Back/forward: `Cmd+[` and `Cmd+]`.
- Reader view for articles: `Cmd+Shift+R` (available on the URL bar icon).
- For web automation prefer the `browser_*` tools — Safari here is for
  verifying what the human sees or when browser tools cannot attach.
- After any action, call `computer_read app_state` again to verify.
"#;

const SYSTEM_SETTINGS_MANUAL: &str = r#"# System Settings

- The search field at the top filters panes; type the setting you need
  instead of hunting the sidebar.
- Accessibility permissions live under Privacy & Security >
  Accessibility; Screen Recording under Privacy & Security >
  Screen Recording.
- To grant zode computer-use permissions: open those panes, enable the
  toggle for the zode app (System Settings may need to be quit and
  reopened for the toggle to appear).
- Keyboard navigation: Tab moves focus between controls; Space toggles
  switches; Return activates buttons.
- After toggling a switch, call `computer_read app_state` again to
  verify the change took effect.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_rejects_traversal_and_control_names() {
        for bad in [
            "",
            "   ",
            "../etc/passwd",
            "a/b",
            "a\\b",
            ".hidden",
            "..",
            ".",
            "app\0name",
            "na\nme",
        ] {
            assert!(sanitize_app_name(bad).is_none(), "must reject {bad:?}");
        }
        assert_eq!(sanitize_app_name(" Finder "), Some("finder".into()));
        assert_eq!(
            sanitize_app_name("System Settings"),
            Some("system settings".into())
        );
    }

    #[test]
    fn builtin_manuals_resolve_for_known_apps() {
        assert!(builtin_manual("finder").unwrap().contains("# Finder"));
        assert!(builtin_manual("safari").unwrap().contains("Cmd+L"));
        assert!(builtin_manual("system settings")
            .unwrap()
            .contains("Accessibility"));
        assert!(builtin_manual("系统设置").is_some());
        assert!(builtin_manual("textedit").is_none());
    }

    #[test]
    fn user_manual_wins_over_the_builtin() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(MANUALS_DIR_NAME)).unwrap();
        std::fs::write(
            dir.path().join(MANUALS_DIR_NAME).join("Finder.md"),
            "user finder manual",
        )
        .unwrap();

        let manual = load_manual(&manuals_dir(dir.path()), "Finder").unwrap();
        assert_eq!(manual, "user finder manual");
        // Case-insensitive fallback: asked about lowercase finder.
        let manual = load_manual(&manuals_dir(dir.path()), "finder").unwrap();
        assert_eq!(manual, "user finder manual");
    }

    #[test]
    fn missing_dir_falls_back_to_the_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let manual = load_manual(&manuals_dir(dir.path()), "Finder").unwrap();
        assert!(manual.contains("# Finder"));
    }

    #[test]
    fn oversized_user_manual_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(MANUALS_DIR_NAME)).unwrap();
        std::fs::write(
            dir.path().join(MANUALS_DIR_NAME).join("finder.md"),
            vec![b'x'; (MAX_MANUAL_BYTES + 1) as usize],
        )
        .unwrap();
        // The unusable user file is skipped; the builtin still informs
        // the agent for the same app.
        let manual = load_manual(&manuals_dir(dir.path()), "Finder").unwrap();
        assert!(manual.contains("# Finder"));
    }

    #[test]
    fn non_utf8_user_manual_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(MANUALS_DIR_NAME)).unwrap();
        std::fs::write(
            dir.path().join(MANUALS_DIR_NAME).join("finder.md"),
            [0xff, 0xfe, 0x00],
        )
        .unwrap();
        let manual = load_manual(&manuals_dir(dir.path()), "Finder").unwrap();
        assert!(manual.contains("# Finder"));
    }

    #[test]
    fn unknown_app_with_no_file_has_no_manual() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_manual(&manuals_dir(dir.path()), "NoSuchApp").is_none());
        assert!(load_manual(&manuals_dir(dir.path()), "../evil").is_none());
    }
}
