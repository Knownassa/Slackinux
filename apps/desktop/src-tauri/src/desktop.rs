//! Small things a desktop chat app is expected to do: show unread messages on
//! the tray icon, start on login, and spell-check in the user's language.

use std::path::PathBuf;

/// Slack puts a mention count, `*` or `!` at the front of the page title while
/// something is unread.
pub fn title_has_unread(title: &str) -> bool {
    let title = title.trim_start();
    if title.starts_with('*') || title.starts_with('!') {
        return true;
    }
    title
        .strip_prefix('(')
        .and_then(|rest| rest.split_once(')'))
        .is_some_and(|(count, _)| count.parse::<u32>().is_ok_and(|count| count > 0))
}

/// Draws a red dot in the lower-right corner of an RGBA icon. Linux trays show
/// no tooltip, so the icon itself has to carry the unread state.
pub fn badged_icon(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut icon = rgba.to_vec();
    if icon.len() != (width as usize) * (height as usize) * 4 {
        return icon;
    }
    let radius = i64::from(width.min(height)) * 9 / 32;
    let center_x = i64::from(width) - radius - 1;
    let center_y = i64::from(height) - radius - 1;
    for y in 0..i64::from(height) {
        for x in 0..i64::from(width) {
            if (x - center_x).pow(2) + (y - center_y).pow(2) <= radius.pow(2) {
                let start = (y * i64::from(width) + x) as usize * 4;
                icon[start..start + 4].copy_from_slice(&[224, 30, 90, 255]);
            }
        }
    }
    icon
}

/// The spell-check dictionaries to ask for: the user's locale, then English.
pub fn spellcheck_languages(locale: Option<&str>) -> Vec<String> {
    let mut languages = Vec::new();
    let preferred = locale
        .unwrap_or_default()
        .split(['.', '@', ':'])
        .next()
        .unwrap_or_default();
    if preferred.len() >= 2 && preferred != "POSIX" {
        languages.push(preferred.to_string());
    }
    if !languages.iter().any(|language| language == "en_US") {
        languages.push("en_US".to_string());
    }
    languages
}

fn autostart_path() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("autostart").join("com.slackinux.desktop"))
}

fn autostart_entry(executable: &str) -> String {
    let escaped = executable.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "[Desktop Entry]\nType=Application\nName=Slackinux\nExec=\"{escaped}\" --hidden\n\
         Icon=slackinux\nTerminal=false\n"
    )
}

pub fn starts_on_login() -> bool {
    autostart_path().is_some_and(|path| path.exists())
}

/// Adds or removes the XDG autostart entry. Started this way, Slackinux opens
/// to the tray.
pub fn set_start_on_login(enabled: bool) -> Result<(), String> {
    let path = autostart_path().ok_or("HOME and XDG_CONFIG_HOME are unavailable")?;
    if !enabled {
        return match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
            _ => Ok(()),
        };
    }
    let executable = std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .ok_or("could not determine the Slackinux executable")?;
    let parent = path.parent().ok_or("invalid autostart path")?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    std::fs::write(&path, autostart_entry(&executable.to_string_lossy()))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_unread_titles() {
        assert!(title_has_unread("(3) general - Acme - Slack"));
        assert!(title_has_unread("* general - Acme - Slack"));
        assert!(title_has_unread("! general - Acme - Slack"));
        assert!(!title_has_unread("general - Acme - Slack"));
        assert!(!title_has_unread("(private) - Acme - Slack"));
    }

    #[test]
    fn badge_changes_only_the_corner() {
        let plain = vec![0_u8; 32 * 32 * 4];
        let badged = badged_icon(&plain, 32, 32);
        assert_eq!(badged.len(), plain.len());
        assert_eq!(&badged[..4], &[0, 0, 0, 0]);
        let near_corner = (22 * 32 + 22) * 4;
        assert_eq!(&badged[near_corner..near_corner + 4], &[224, 30, 90, 255]);
    }

    #[test]
    fn spellcheck_follows_the_locale() {
        assert_eq!(
            spellcheck_languages(Some("bn_BD.UTF-8")),
            ["bn_BD", "en_US"]
        );
        assert_eq!(spellcheck_languages(Some("en_US.UTF-8")), ["en_US"]);
        assert_eq!(spellcheck_languages(Some("C")), ["en_US"]);
        assert_eq!(spellcheck_languages(None), ["en_US"]);
    }

    #[test]
    fn autostart_entry_quotes_the_executable() {
        let entry = autostart_entry("/home/a b/Slack\"inux");
        assert!(entry.contains("Exec=\"/home/a b/Slack\\\"inux\" --hidden\n"));
    }
}
