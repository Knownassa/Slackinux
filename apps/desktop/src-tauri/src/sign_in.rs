//! Sign-in through the system browser, the way Slack's own desktop app does it.
//!
//! 1. Slackinux opens `https://slack.com/ssb/signin` in the default browser.
//! 2. After sign-in, Slack hands the browser a `slack://…/magic-login/…` link,
//!    which the desktop passes back to Slackinux.
//! 3. Slackinux redeems the one-time token in a hidden webview that shares the
//!    main window's profile, so the session cookie lands where the app reads it.
//!
//! Any web page can ask the desktop to open a `slack://` link, so a link that
//! Slackinux did not ask for could sign the user into someone else's account.
//! Such a link is only redeemed after the user confirms it. Tokens are never
//! logged.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use log::{info, warn};
use tauri::webview::PageLoadEvent;
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use url::Url;

pub const BROWSER_SIGN_IN_URL: &str = "https://slack.com/ssb/signin";
const CLIENT_URL: &str = "https://app.slack.com/client";
const REDEEM_PATH: &str = "/api/auth.loginMagicBulk";
/// How long a sign-in started from Slackinux may take before its link needs
/// confirmation again.
const PENDING_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Redirect chains can ask for the browser twice; only one tab should open.
const REOPEN_GUARD: Duration = Duration::from_secs(3);
const REDEEM_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TOKENS: usize = 20;
const READ_BODY_JS: &str =
    "(document.querySelector('pre') || document.body || {}).textContent || ''";

static WINDOW_ID: AtomicU32 = AtomicU32::new(0);

/// A one-time sign-in handed over by the browser.
#[derive(Clone, PartialEq, Eq)]
pub struct MagicLogin {
    host: String,
    tokens: Vec<String>,
}

impl MagicLogin {
    fn redeem_url(&self) -> Option<Url> {
        let mut url = Url::parse(&format!("https://{}{REDEEM_PATH}", self.host)).ok()?;
        url.query_pairs_mut()
            .append_pair("magic_tokens", &self.tokens.join(","))
            .append_pair("ssb", "1");
        Some(url)
    }

    /// Team IDs and host only: safe to show and to log.
    pub fn describe(&self) -> String {
        let teams = self
            .tokens
            .iter()
            .filter_map(|token| token.strip_prefix("z-app-")?.split('-').next())
            .collect::<Vec<_>>()
            .join(", ");
        if teams.is_empty() {
            self.host.clone()
        } else {
            format!("{teams} on {}", self.host)
        }
    }
}

/// Parses `slack://<TEAM>/magic-login/<token>` and `slack://login-v2?…`.
/// Returns `None` for every other link, including ones naming a non-Slack host.
pub fn parse_magic_link(value: &str) -> Option<MagicLogin> {
    let link = Url::parse(value).ok()?;
    if link.scheme() != "slack" {
        return None;
    }
    let parameter = |name: &str| {
        link.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };

    let (host, tokens) = if link
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("login-v2"))
    {
        let host = redeem_host(parameter("0.host").as_deref())?;
        let tokens = parameter("0.tokens")?
            .split('_')
            .filter(|token| is_token(token))
            .map(str::to_string)
            .collect::<Vec<_>>();
        (host, tokens)
    } else {
        // The team ID is the URL host and the rest is the path. Some URL openers
        // lowercase the host, so the ID is uppercased again.
        let segments = link
            .host_str()
            .into_iter()
            .chain(link.path().split('/'))
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>();
        let tokens = segments
            .windows(3)
            .filter_map(|part| {
                let team = part[0].to_ascii_uppercase();
                (part[1].eq_ignore_ascii_case("magic-login")
                    && is_team_id(&team)
                    && is_token(part[2]))
                .then(|| format!("z-app-{team}-{}", part[2]))
            })
            .collect::<Vec<_>>();
        (redeem_host(parameter("host").as_deref())?, tokens)
    };

    if tokens.is_empty() || tokens.len() > MAX_TOKENS {
        return None;
    }
    Some(MagicLogin { host, tokens })
}

/// `slack.com` (or no host) means `app.slack.com`; anything that is not a plain
/// Slack host name is refused.
fn redeem_host(host: Option<&str>) -> Option<String> {
    let host = host.unwrap_or_default().trim().to_ascii_lowercase();
    if host.is_empty() || host == "slack.com" {
        return Some("app.slack.com".into());
    }
    let plain = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    (plain && host.ends_with(".slack.com")).then_some(host)
}

fn is_team_id(value: &str) -> bool {
    (5..=51).contains(&value.len())
        && value.starts_with(['T', 'E'])
        && value.chars().all(|c| c.is_ascii_alphanumeric())
}

fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    SignedIn,
    ContinueInBrowser(Url),
    Failed(String),
}

/// Reads the `auth.loginMagicBulk` answer. Slack reports `ok: true` even when a
/// token is rejected, so the per-token results decide.
pub fn parse_response(body: &str) -> Outcome {
    let Ok(response) = serde_json::from_str::<serde_json::Value>(body.trim()) else {
        return Outcome::Failed("unexpected_response".into());
    };
    if response["ok"] != true {
        return Outcome::Failed(error_code(&response["error"]));
    }
    let Some(results) = response["token_results"].as_object() else {
        return Outcome::SignedIn;
    };
    if let Some(redirect) = results
        .values()
        .find_map(|result| result["auth_redir"].as_str())
    {
        return match Url::parse(redirect) {
            Ok(url)
                if url.scheme() == "https"
                    && url
                        .host_str()
                        .is_some_and(crate::navigation::is_slack_owned_host) =>
            {
                Outcome::ContinueInBrowser(url)
            }
            _ => Outcome::Failed("invalid_auth_redirect".into()),
        };
    }
    if results.is_empty() || results.values().any(|result| result["ok"] == true) {
        return Outcome::SignedIn;
    }
    Outcome::Failed(
        results
            .values()
            .next()
            .map_or_else(|| "unknown_error".into(), |r| error_code(&r["error"])),
    )
}

/// Keeps only the short machine code, so nothing else from the server is shown.
fn error_code(value: &serde_json::Value) -> String {
    let code = value
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || *c == '_')
        .take(40)
        .collect::<String>();
    if code.is_empty() {
        "unknown_error".into()
    } else {
        code
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Acceptance {
    /// Slackinux asked for this sign-in.
    Expected,
    /// Nothing asked for it: confirm with the user first.
    Unexpected,
    /// The same link arrived again.
    Duplicate,
}

#[derive(Default)]
pub struct SignInState {
    pending_since: Option<Instant>,
    seen: Vec<String>,
}

impl SignInState {
    /// Records that the user started a browser sign-in. Returns `false` when a
    /// tab was opened moments ago and another one is not wanted.
    fn start(&mut self, now: Instant) -> bool {
        let reopen = self
            .pending_since
            .is_none_or(|since| now.duration_since(since) >= REOPEN_GUARD);
        if reopen {
            self.pending_since = Some(now);
        }
        reopen
    }

    fn accept(&mut self, login: &MagicLogin, now: Instant) -> Acceptance {
        if login.tokens.iter().all(|token| self.seen.contains(token)) {
            return Acceptance::Duplicate;
        }
        self.seen.extend(login.tokens.iter().cloned());
        let excess = self.seen.len().saturating_sub(MAX_TOKENS * 3);
        self.seen.drain(..excess);
        // One started sign-in accepts one link.
        match self.pending_since.take() {
            Some(since) if now.duration_since(since) <= PENDING_LIFETIME => Acceptance::Expected,
            _ => Acceptance::Unexpected,
        }
    }

    fn forget(&mut self, login: &MagicLogin) {
        self.seen.retain(|token| !login.tokens.contains(token));
    }
}

fn state(app: &tauri::AppHandle) -> Option<tauri::State<'_, Mutex<SignInState>>> {
    app.try_state::<Mutex<SignInState>>()
}

/// Opens Slack's desktop sign-in page in the default browser. Safe to call from
/// a WebKit callback: the browser is launched from its own thread.
pub fn start_browser_sign_in(app: &tauri::AppHandle) {
    let Some(sign_in) = state(app) else {
        return;
    };
    let open = sign_in
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .start(Instant::now());
    if !open {
        return;
    }
    info!("sign-in: continuing in the default browser");
    let app = app.clone();
    std::thread::spawn(move || {
        if let Err(error) = crate::portal::open_uri(BROWSER_SIGN_IN_URL) {
            warn!("sign-in: could not open the browser: {error}");
            show_error(
                &app,
                &format!(
                    "Slackinux could not open your browser.\n\nOpen {BROWSER_SIGN_IN_URL} \
                     in a browser to sign in."
                ),
            );
        }
    });
}

/// Handles a sign-in link from the desktop. The main window must exist.
pub fn handle_magic_login(app: &tauri::AppHandle, login: MagicLogin) {
    let Some(sign_in) = state(app) else {
        return;
    };
    let acceptance = sign_in
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .accept(&login, Instant::now());
    match acceptance {
        Acceptance::Duplicate => info!("sign-in: ignored a repeated link"),
        Acceptance::Expected => redeem(app, &login),
        Acceptance::Unexpected => {
            let confirm = app.clone();
            app.dialog()
                .message(format!(
                    "A sign-in link arrived that Slackinux did not ask for.\n\n\
                     Sign in to {}? Choose Cancel unless you just signed in to it in your \
                     browser.",
                    login.describe()
                ))
                .title("Slackinux — Confirm sign-in")
                .buttons(MessageDialogButtons::OkCancelCustom(
                    "Sign In".into(),
                    "Cancel".into(),
                ))
                .show(move |approved| {
                    if approved {
                        redeem(&confirm, &login);
                    } else if let Some(sign_in) = state(&confirm) {
                        sign_in
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .forget(&login);
                    }
                });
        }
    }
}

fn redeem(app: &tauri::AppHandle, login: &MagicLogin) {
    let Some(url) = login.redeem_url() else {
        return;
    };
    info!(
        "sign-in: redeeming a browser sign-in for {}",
        login.describe()
    );
    let label = format!("signin-{}", WINDOW_ID.fetch_add(1, Ordering::Relaxed));
    let handle = app.clone();
    let builder = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(url))
        .title("Slackinux — Signing in")
        .visible(false)
        .skip_taskbar(true)
        .user_agent(&crate::navigation::slack_masked_user_agent())
        .on_page_load(move |window, payload| {
            if payload.event() != PageLoadEvent::Finished || payload.url().path() != REDEEM_PATH {
                return;
            }
            let app = handle.clone();
            let redeeming = window.clone();
            let _ = window.with_webview(move |webview| {
                use javascriptcore::ValueExt;
                use webkit2gtk::gio::Cancellable;
                use webkit2gtk::WebViewExt;
                webview.inner().evaluate_javascript(
                    READ_BODY_JS,
                    None,
                    None,
                    None::<&Cancellable>,
                    move |result| {
                        let outcome = match result {
                            Ok(value) => parse_response(&value.to_str()),
                            Err(_) => Outcome::Failed("unreadable_response".into()),
                        };
                        let _ = redeeming.destroy();
                        finish(&app, outcome);
                    },
                );
            });
        });
    // Same profile as the main window, so the session cookie is shared.
    let webkit_data_dir = app.path().app_data_dir().map(|dir| dir.join("webkit"));
    let builder = match webkit_data_dir {
        Ok(dir) if dir.exists() => builder.data_directory(dir),
        _ => builder,
    };
    if let Err(error) = builder.build() {
        warn!("sign-in: could not create the sign-in window: {error}");
        finish(app, Outcome::Failed("no_window".into()));
        return;
    }

    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(REDEEM_TIMEOUT);
        if let Some(window) = app.get_webview_window(&label) {
            let _ = window.destroy();
            finish(&app, Outcome::Failed("timed_out".into()));
        }
    });
}

fn finish(app: &tauri::AppHandle, outcome: Outcome) {
    match outcome {
        Outcome::SignedIn => {
            info!("sign-in: signed in");
            if let Some(main) = app.get_webview_window("main") {
                if let Ok(url) = Url::parse(CLIENT_URL) {
                    let _ = main.navigate(url);
                }
                let _ = main.show();
                let _ = main.set_focus();
            }
        }
        Outcome::ContinueInBrowser(url) => {
            info!("sign-in: Slack asked for another step in the browser");
            if let Some(sign_in) = state(app) {
                sign_in
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pending_since = Some(Instant::now());
            }
            std::thread::spawn(move || {
                if let Err(error) = crate::portal::open_uri(url.as_str()) {
                    warn!("sign-in: could not open the browser: {error}");
                }
            });
        }
        Outcome::Failed(reason) => {
            warn!("sign-in: failed ({reason})");
            show_error(
                app,
                &format!(
                    "Slackinux could not finish signing in ({reason}).\n\nChoose Account → \
                     Sign In with Browser to try again."
                ),
            );
        }
    }
}

fn show_error(app: &tauri::AppHandle, message: &str) {
    app.dialog()
        .message(message)
        .title("Slackinux — Sign In")
        .kind(MessageDialogKind::Error)
        .show(|_| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_magic_login_links() {
        let login =
            parse_magic_link("slack://t12345678/magic-login/AbCdEf-123?host=slack.com").unwrap();
        assert_eq!(login.host, "app.slack.com");
        assert_eq!(login.tokens, ["z-app-T12345678-AbCdEf-123"]);
        assert_eq!(login.describe(), "T12345678 on app.slack.com");
        assert_eq!(
            login.redeem_url().unwrap().as_str(),
            "https://app.slack.com/api/auth.loginMagicBulk\
             ?magic_tokens=z-app-T12345678-AbCdEf-123&ssb=1"
        );
    }

    #[test]
    fn parses_login_v2_links() {
        let login = parse_magic_link(
            "slack://login-v2?0.host=slack.com&0.tokens=z-app-T12345678-aa_z-app-T87654321-bb",
        )
        .unwrap();
        assert_eq!(login.tokens.len(), 2);
    }

    #[test]
    fn refuses_other_hosts_and_links() {
        for link in [
            "slack://T12345678/magic-login/abc?host=evil.example",
            "slack://T12345678/magic-login/abc?host=slack.com.evil.example",
            "slack://T12345678/magic-login/abc?host=a@evil.example%2F.slack.com",
            "slack://login-v2?0.host=evil.example&0.tokens=z-app-T12345678-aa",
            "slack://channel?team=T123&id=C456",
            "https://slack.com/magic-login/abc",
        ] {
            assert!(parse_magic_link(link).is_none(), "{link}");
        }
    }

    #[test]
    fn a_started_sign_in_accepts_one_link_once() {
        let first = parse_magic_link("slack://T12345678/magic-login/one").unwrap();
        let second = parse_magic_link("slack://T12345678/magic-login/two").unwrap();
        let now = Instant::now();
        let mut state = SignInState::default();
        assert!(state.start(now));
        assert!(!state.start(now + Duration::from_secs(1)));
        assert_eq!(state.accept(&first, now), Acceptance::Expected);
        assert_eq!(state.accept(&first, now), Acceptance::Duplicate);
        assert_eq!(state.accept(&second, now), Acceptance::Unexpected);
        state.forget(&second);
        assert_eq!(state.accept(&second, now), Acceptance::Unexpected);
    }

    #[test]
    fn an_old_started_sign_in_needs_confirmation() {
        let login = parse_magic_link("slack://T12345678/magic-login/one").unwrap();
        let now = Instant::now();
        let mut state = SignInState::default();
        state.start(now);
        assert_eq!(
            state.accept(&login, now + PENDING_LIFETIME + Duration::from_secs(1)),
            Acceptance::Unexpected
        );
    }

    #[test]
    fn reads_the_per_token_result() {
        assert_eq!(
            parse_response(r#"{"ok":true,"token_results":{"t":{"ok":true}}}"#),
            Outcome::SignedIn
        );
        assert_eq!(
            parse_response(
                r#"{"ok":true,"token_results":{"t":{"ok":false,"error":"invalid_token"}}}"#
            ),
            Outcome::Failed("invalid_token".into())
        );
        assert_eq!(
            parse_response(
                r#"{"ok":true,"token_results":{"t":{"ok":false,"auth_redir":"https://evil.example/"}}}"#
            ),
            Outcome::Failed("invalid_auth_redirect".into())
        );
        assert_eq!(
            parse_response("<html>"),
            Outcome::Failed("unexpected_response".into())
        );
    }
}
