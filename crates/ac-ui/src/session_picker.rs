//! User-invoked native session panels. No dialog is opened by tests or startup.
//! The caller must dispatch these functions with AppHandle::run_on_main_thread.
use std::path::PathBuf;

#[cfg(any(target_os = "macos", test))]
fn accepted_response(response: isize) -> Result<bool, String> {
    match response {
        1 => Ok(true),
        0 => Ok(false),
        _ => Err(format!(
            "The native session panel could not finish (response {response})"
        )),
    }
}

fn suggested_name(name: &str, suffix: &str) -> Result<String, String> {
    if !matches!(suffix, "as" | "ac-session.json" | "json") {
        return Err("Unsupported session file extension".into());
    }
    if name.chars().count() > 120 {
        return Err("Session name exceeds 120 characters".into());
    }
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || c == '/' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = if cleaned.is_empty() {
        "Discrete4 session"
    } else {
        &cleaned
    };
    let lower = cleaned.to_ascii_lowercase();
    let stem = [".ac-session.json", ".json", ".as"]
        .iter()
        .find_map(|extension| {
            lower
                .ends_with(extension)
                .then(|| &cleaned[..cleaned.len() - extension.len()])
        })
        .unwrap_or(cleaned);
    Ok(format!(
        "{}.{}",
        if stem.is_empty() {
            "Discrete4 session"
        } else {
            stem
        },
        suffix
    ))
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSOpenPanel, NSSavePanel};
    use objc2_foundation::{NSArray, NSString, NSURL};

    fn selected_path(url: Option<objc2::rc::Retained<NSURL>>) -> Result<PathBuf, String> {
        let url = url.ok_or("The session panel did not return a file")?;
        if !url.isFileURL() {
            return Err("Choose a local session file".into());
        }
        let value = url.path().ok_or("The session file has no path")?;
        let path = PathBuf::from(value.to_string());
        if !path.is_absolute() || path.file_name().is_none() {
            return Err("Choose an absolute session file path".into());
        }
        Ok(path)
    }

    // Extension filtering also supports the app's older supported macOS builds
    // and custom .as suffix without requiring a registered UTType or new OS API.
    #[allow(deprecated)]
    fn set_file_types(panel: &NSSavePanel, extensions: &[&str]) {
        let names: Vec<_> = extensions
            .iter()
            .map(|name| NSString::from_str(name))
            .collect();
        let refs: Vec<_> = names.iter().map(|name| &**name).collect();
        panel.setAllowedFileTypes(Some(&NSArray::from_slice(&refs)));
        panel.setAllowsOtherFileTypes(false);
        panel.setTreatsFilePackagesAsDirectories(false);
        panel.setExtensionHidden(false);
    }

    fn choose_file(title: &str, extensions: &[&str]) -> Result<Option<PathBuf>, String> {
        let main =
            MainThreadMarker::new().ok_or("Open session must run on the native main thread")?;
        let panel = NSOpenPanel::openPanel(main);
        panel.setCanChooseDirectories(false);
        panel.setCanChooseFiles(true);
        panel.setAllowsMultipleSelection(false);
        panel.setResolvesAliases(false);
        panel.setCanDownloadUbiquitousContents(false);
        set_file_types(&panel, extensions);
        panel.setTitle(Some(&NSString::from_str(title)));
        panel.setPrompt(Some(&NSString::from_str("Open")));
        if !accepted_response(panel.runModal())? {
            return Ok(None);
        }
        selected_path(panel.URL()).map(Some)
    }

    pub fn choose_open() -> Result<Option<PathBuf>, String> {
        choose_file("Open Discrete4 session", &["as", "json"])
    }

    pub fn choose_cabinet() -> Result<Option<PathBuf>, String> {
        choose_file(
            "Import cabinet model data · library or panel archive",
            &["dylib", "bz2"],
        )
    }

    pub fn choose_save(name: &str, suffix: &str) -> Result<Option<PathBuf>, String> {
        let filename = suggested_name(name, suffix)?;
        let main =
            MainThreadMarker::new().ok_or("Save session must run on the native main thread")?;
        let panel = NSSavePanel::savePanel(main);
        set_file_types(&panel, &[if suffix == "as" { "as" } else { "json" }]);
        panel.setCanCreateDirectories(true);
        panel.setTitle(Some(&NSString::from_str("Save Discrete4 session")));
        panel.setPrompt(Some(&NSString::from_str("Save")));
        panel.setNameFieldStringValue(&NSString::from_str(&filename));
        // NSSavePanel supplies the native existing-file replacement confirmation.
        // The caller writes only after this accepted result, never on cancel.
        if !accepted_response(panel.runModal())? {
            return Ok(None);
        }
        selected_path(panel.URL()).map(Some)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use gtk::prelude::*;

    fn selected_path(dialog: &gtk::FileChooserNative) -> Result<PathBuf, String> {
        let path = dialog
            .filename()
            .ok_or("The session panel did not return a file")?;
        if !path.is_absolute() || path.file_name().is_none() {
            return Err("Choose an absolute session file path".into());
        }
        Ok(path)
    }

    fn add_filter(dialog: &gtk::FileChooserNative, extensions: &[&str]) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Discrete4 session"));
        for extension in extensions {
            filter.add_pattern(&format!("*.{extension}"));
        }
        dialog.add_filter(filter);
    }

    // The app window the dialog belongs to, so it stays on top of it.
    fn parent_window() -> Option<gtk::Window> {
        let windows: Vec<gtk::Window> = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Window>().ok())
            .filter(|w| w.is_visible())
            .collect();
        windows
            .iter()
            .find(|w| w.is_active())
            .or_else(|| windows.first())
            .cloned()
    }

    // A typed name keeps the session extension, as the macOS panel enforces.
    fn with_suffix(path: PathBuf, suffix: &str) -> Result<PathBuf, String> {
        let wanted = format!(".{suffix}");
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("Choose a session file name")?;
        let lower = name.to_lowercase();
        let has = |ext: &str| lower.len() > ext.len() && lower.ends_with(ext);
        // A plain .json name is already a valid choice for the JSON formats.
        if has(&wanted) || (suffix != "as" && has(".json")) {
            return Ok(path);
        }
        let fixed = path.with_file_name(format!("{name}{wanted}"));
        // GTK only asked about replacing the name as typed.
        if fixed.exists() {
            return Err(format!(
                "{} already exists. Select it in the save dialog to replace it.",
                fixed.display()
            ));
        }
        Ok(fixed)
    }

    // The caller dispatches on the GTK main thread, where run() nests a main
    // loop the same way NSSavePanel::runModal does on macOS.
    fn choose_file(title: &str, extensions: &[&str]) -> Result<Option<PathBuf>, String> {
        let parent = parent_window();
        let dialog = gtk::FileChooserNative::new(
            Some(title),
            parent.as_ref(),
            gtk::FileChooserAction::Open,
            Some("Open"),
            Some("Cancel"),
        );
        dialog.set_select_multiple(false);
        dialog.set_local_only(true);
        add_filter(&dialog, extensions);
        let result = if dialog.run() == gtk::ResponseType::Accept {
            selected_path(&dialog).map(Some)
        } else {
            Ok(None)
        };
        dialog.destroy();
        result
    }

    pub fn choose_open() -> Result<Option<PathBuf>, String> {
        choose_file("Open Discrete4 session", &["as", "json"])
    }

    pub fn choose_cabinet() -> Result<Option<PathBuf>, String> {
        choose_file(
            "Import cabinet model data · library or panel archive",
            &["dylib", "bz2"],
        )
    }

    pub fn choose_save(name: &str, suffix: &str) -> Result<Option<PathBuf>, String> {
        let filename = suggested_name(name, suffix)?;
        let parent = parent_window();
        let dialog = gtk::FileChooserNative::new(
            Some("Save Discrete4 session"),
            parent.as_ref(),
            gtk::FileChooserAction::Save,
            Some("Save"),
            Some("Cancel"),
        );
        dialog.set_local_only(true);
        dialog.set_create_folders(true);
        // GTK supplies the existing-file replacement confirmation; the caller
        // writes only after this accepted result, never on cancel.
        dialog.set_do_overwrite_confirmation(true);
        dialog.set_current_name(&filename);
        add_filter(&dialog, &[if suffix == "as" { "as" } else { "json" }]);
        let result = if dialog.run() == gtk::ResponseType::Accept {
            selected_path(&dialog)
                .and_then(|path| with_suffix(path, suffix))
                .map(Some)
        } else {
            Ok(None)
        };
        dialog.destroy();
        result
    }
}

pub fn choose_open() -> Result<Option<PathBuf>, String> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        platform::choose_open()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("Native session selection is not available on this platform".into())
    }
}

pub fn choose_cabinet() -> Result<Option<PathBuf>, String> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        platform::choose_cabinet()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("Cabinet import is unavailable on this platform".into())
    }
}

pub fn choose_save(name: &str, suffix: &str) -> Result<Option<PathBuf>, String> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        platform::choose_save(name, suffix)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = suggested_name(name, suffix)?;
        Err("Native session selection is not available on this platform".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests deliberately never call either native panel function.
    #[test]
    fn native_abort_or_unexpected_response_is_not_reported_as_user_cancellation() {
        assert!(accepted_response(1).unwrap());
        assert!(!accepted_response(0).unwrap());
        assert!(accepted_response(-1001).is_err());
        assert!(accepted_response(17).is_err());
    }

    #[test]
    fn default_file_names_are_plain_and_keep_the_selected_format() {
        assert_eq!(suggested_name("My setup.as", "as").unwrap(), "My setup.as");
        assert_eq!(
            suggested_name("  My setup.AS  ", "ac-session.json").unwrap(),
            "My setup.ac-session.json"
        );
        assert_eq!(suggested_name("观察", "as").unwrap(), "观察.as");
        assert_eq!(
            suggested_name("", "json").unwrap(),
            "Discrete4 session.json"
        );
        assert_eq!(
            suggested_name("../../name\n", "as").unwrap(),
            ".._.._name.as"
        );
    }

    #[test]
    fn unsupported_or_oversized_picker_names_fail_without_opening_a_panel() {
        assert!(suggested_name("session", "afx").is_err());
        assert!(suggested_name(&"x".repeat(121), "as").is_err());
    }
}
