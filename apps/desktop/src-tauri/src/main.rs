#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod deep_links;
#[cfg(target_os = "linux")]
mod desktop;
mod diagnostics;
mod error;
#[cfg(target_os = "linux")]
mod gpu;
#[cfg(target_os = "linux")]
mod huddle_browser;
#[cfg(target_os = "linux")]
mod huddles;
mod navigation;
mod notifications;
#[cfg(target_os = "linux")]
mod permissions;
mod portal;
mod renderer;
mod runtime;
mod settings;
#[cfg(target_os = "linux")]
mod sign_in;
mod theme;
mod updates;

use std::env;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use error::{AppError, AppResult};
use log::{error, info, warn};
use notifications::NotificationManager;
use renderer::{webkit::WebKitRenderer, SlackRenderer};
use tauri::{
    menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager, WebviewUrl, WebviewWindowBuilder,
};
use url::Url;

struct AppState {
    renderer: Arc<dyn SlackRenderer>,
    notif_mgr: Arc<NotificationManager>,
    data_dir: std::path::PathBuf,
    zoom_level: Arc<AtomicU16>,
    graphics_mode: Arc<std::sync::Mutex<settings::GraphicsMode>>,
    theme_preference: Arc<std::sync::Mutex<settings::ThemePreference>>,
    auto_check_updates: Arc<AtomicBool>,
    last_update_check_unix: Arc<AtomicI64>,
    #[cfg(target_os = "linux")]
    permission_broker: Arc<permissions::PermissionBroker>,
    #[cfg(target_os = "linux")]
    media_activity: Arc<renderer::webkit::MediaActivity>,
    #[cfg(target_os = "linux")]
    huddle_browser: Arc<std::sync::Mutex<Option<String>>>,
}

/// Slack links can race the final part of application setup when a second
/// process is launched during startup. Preserve them until the renderer has been
/// managed by Tauri. Never log these: a sign-in link carries a one-time token.
static PENDING_SLACK_LINKS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

impl AppState {
    /// Rebuilds the persisted settings snapshot from the live state.
    fn settings(&self) -> settings::Settings {
        settings::Settings {
            zoom_level: self.zoom_level.load(Ordering::Relaxed),
            dnd: self.notif_mgr.is_dnd(),
            graphics_mode: *self.graphics_mode.lock().unwrap(),
            gpu_preference: None,
            theme_preference: *self.theme_preference.lock().unwrap(),
            auto_check_updates: self.auto_check_updates.load(Ordering::Relaxed),
            last_update_check_unix: self.last_update_check_unix.load(Ordering::Relaxed),
            #[cfg(target_os = "linux")]
            huddle_browser: self.huddle_browser.lock().unwrap().clone(),
        }
    }

    fn set_last_update_check(&self, unix: i64) {
        self.last_update_check_unix.store(unix, Ordering::Relaxed);
    }
}

fn main() -> AppResult<()> {
    wait_for_restart_parent();
    runtime::prefer_host_webkit_for_appimage();
    diagnostics::init_logging();

    let version = env!("CARGO_PKG_VERSION");
    info!("Slackinux v{version} starting");

    let session_type = env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
    let desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into());
    info!("session: {session_type}, desktop: {desktop}");

    #[cfg(target_os = "linux")]
    log_webkit_version();

    let zoom_level = Arc::new(AtomicU16::new(10));

    // --- Renderer selection ---
    // Default and recommended backend is WebKitGTK. The CEF backend is an
    // experimental, unverified opt-in (`--renderer=cef`); see renderer/cef.rs.
    let args: Vec<String> = env::args().collect();
    let renderer_is_cef = args.iter().any(|a| a == "--renderer=cef");
    let use_cef = {
        #[cfg(feature = "cef")]
        {
            renderer_is_cef
        }
        #[cfg(not(feature = "cef"))]
        {
            false
        }
    };
    if renderer_is_cef && !use_cef {
        warn!(
            "renderer: --renderer=cef requires the 'cef' cargo feature; \
             falling back to WebKitGTK"
        );
    }

    let zoom_level_menu = zoom_level.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            handle_slack_launch_args(app, &argv);
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                // The custom GTK titlebar owns decoration state; restoring a
                // stale `decorated` flag collapses the frame to 1x1. Visibility
                // stays with the app, so a hidden start or the hidden sign-in
                // window is never shown by restored state.
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all().difference(
                        tauri_plugin_window_state::StateFlags::DECORATIONS
                            | tauri_plugin_window_state::StateFlags::VISIBLE,
                    ),
                )
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(Mutex::new(sign_in::SignInState::default()))
        .setup(move |app| {
            // These all start other programs, so they run beside the UI thread
            // instead of holding up the first window.
            #[cfg(target_os = "linux")]
            std::thread::spawn(|| {
                // AppImages do not have a traditional installer. Repair the
                // stable launcher on every start so moving the AppImage or
                // updating it cannot leave Slack links pointing at an
                // obsolete mount path or the compatibility dynamic loader.
                if let Err(err) = deep_links::ensure_linux_handler() {
                    warn!("could not repair Slack URL handler: {err}");
                } else {
                    info!("Slack URL handler is registered");
                }
                if desktop::starts_on_login() {
                    if let Err(err) = desktop::set_start_on_login(true) {
                        warn!("could not refresh the start-on-login entry: {err}");
                    }
                }
                log_media_capabilities();
            });

            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir).ok();
            migrate_legacy_data_dir(&data_dir);
            info!(
                "profile path: {}",
                redact_path(&data_dir.display().to_string())
            );

            let user_settings = settings::Settings::load(&data_dir);
            info!(
                "loaded settings: zoom={}x, dnd={}, theme={}",
                f64::from(user_settings.zoom_level) / 10.0,
                user_settings.dnd,
                user_settings.theme_preference
            );

            #[cfg(target_os = "linux")]
            {
                let applied = gpu::apply(user_settings.graphics_mode, &data_dir);
                info!("graphics: {}", applied.describe());
            }

            let slack_url = "https://app.slack.com/client"
                .parse::<Url>()
                .map_err(|e| AppError::InvalidUrl(e.to_string()))?;

            // Profile-bound WebContext: cookies/session for the main webview
            // (and any SSO popups that use the same data directory) persist
            // under the app profile rather than WebKit's global default
            // location. If the directory cannot be prepared, fall back to a
            // fresh context instead of panicking.
            let webkit_data_dir = data_dir.join("webkit");
            let shared_context = std::fs::create_dir_all(&webkit_data_dir).is_ok();
            if !shared_context {
                warn!("WebKit data directory unavailable; using a fresh session context");
            }

            let window_builder = WebviewWindowBuilder::new(
                app,
                "main",
                WebviewUrl::App("bootstrap/index.html".into()),
            )
            .title("Slackinux")
            .inner_size(1280.0, 800.0)
            .min_inner_size(800.0, 560.0)
            .resizable(true)
            .decorations(true)
            .transparent(false)
            .visible(false)
            .theme(match user_settings.theme_preference {
                settings::ThemePreference::System => None,
                settings::ThemePreference::Light => Some(tauri::Theme::Light),
                settings::ThemePreference::Dark => Some(tauri::Theme::Dark),
            });
            let window_builder = if shared_context {
                window_builder.data_directory(webkit_data_dir.clone())
            } else {
                window_builder
            };
            let window = window_builder.build().map_err(AppError::Tauri)?;

            let theme_preference = Arc::new(std::sync::Mutex::new(user_settings.theme_preference));

            let download_dir = app
                .path()
                .download_dir()
                .unwrap_or_else(|_| data_dir.join("downloads"));
            std::fs::create_dir_all(&download_dir).ok();

            let notif_mgr = Arc::new(NotificationManager::new());
            notif_mgr.set_dnd(user_settings.dnd);
            zoom_level.store(user_settings.zoom_level, Ordering::Relaxed);

            // --- Tray (needed before renderer setup for title callback) ---
            let tray_show = MenuItemBuilder::with_id("tray_show", "Show Slackinux").build(app)?;
            let tray_quit =
                MenuItemBuilder::with_id("tray_quit", "Quit").accelerator("CmdOrCtrl+Q").build(app)?;
            let tray_sign_in =
                MenuItemBuilder::with_id("login_browser", "Sign In with Browser…").build(app)?;
            let tray_menu = MenuBuilder::new(app)
                .item(&tray_show)
                .item(&tray_sign_in)
                .item(&tray_quit)
                .build()?;

            let tray_icon = app
                .default_window_icon()
                .cloned()
                .ok_or_else(|| AppError::Other("the bundled application icon is missing".into()))?;
            let tray = TrayIconBuilder::new()
                .icon(tray_icon)
                .tooltip("Slackinux")
                .menu(&tray_menu)
                .show_menu_on_left_click(true)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            if window.is_visible().unwrap_or(false) {
                                let _ = window.hide();
                            } else {
                                let _ = window.show();
                                let _ = window.set_focus();
                            }
                        }
                    }
                })
                .build(app)?;

            // --- Renderer ---
            #[cfg(target_os = "linux")]
            let permission_broker = {
                let broker = Arc::new(permissions::PermissionBroker::load(&data_dir));
                info!(
                    "media permission broker: loaded, {} managed permission(s)",
                    broker.managed_total()
                );
                broker
            };

            #[cfg(target_os = "linux")]
            let media_activity =
                Arc::new(renderer::webkit::MediaActivity::default());

            let renderer: Arc<dyn SlackRenderer> = if use_cef {
                info!(
                    "renderer: using experimental CEF backend (not end-to-end verified); \
                     media/codec features will report unavailable"
                );
                #[cfg(feature = "cef")]
                {
                    Arc::new(renderer::cef::CefRenderer::new(window.clone()))
                }
                #[cfg(not(feature = "cef"))]
                {
                    unreachable!("use_cef is false without the cef feature")
                }
            } else {
                let webkit = Arc::new(WebKitRenderer::new(
                    window.clone(),
                    download_dir,
                    data_dir.clone(),
                ));

                // WebKitGTK-only wiring (navigation policy, downloads, media
                // permissions, notifications, title tracking).
                #[cfg(target_os = "linux")]
                {
                    let tt = tray.clone();
                    let plain_icon = app.default_window_icon().map(|icon| {
                        (icon.rgba().to_vec(), icon.width(), icon.height())
                    });
                    let shows_unread = AtomicBool::new(false);
                    let handle = app.handle().clone();
                    let win_title = window.clone();
                    webkit.setup_linux(
                        move |title| {
                            let unread = parse_unread_count(title);
                            if unread > 0 {
                                let _: Result<(), _> = tt.set_tooltip(Some(format!("Slackinux ({unread})")));
                            } else {
                                let _: Result<(), _> = tt.set_tooltip(Some("Slackinux"));
                            }
                            // Linux trays rewrite an icon file on every change,
                            // so only touch the icon when the state flips.
                            let has_unread = desktop::title_has_unread(title);
                            if shows_unread.swap(has_unread, Ordering::Relaxed) != has_unread {
                                if let Some((rgba, width, height)) = plain_icon.as_ref() {
                                    let pixels = if has_unread {
                                        desktop::badged_icon(rgba, *width, *height)
                                    } else {
                                        rgba.clone()
                                    };
                                    let icon =
                                        tauri::image::Image::new_owned(pixels, *width, *height);
                                    let _ = tt.set_icon(Some(icon));
                                }
                            }
                            let _ = win_title.set_title(title);
                        },
                        notif_mgr.clone(),
                        handle,
                        permission_broker.clone(),
                        media_activity.clone(),
                    );
                }

                webkit
            };

            let handle = app.handle().clone();
            let graphics_mode =
                Arc::new(std::sync::Mutex::new(user_settings.graphics_mode));
            #[cfg(target_os = "linux")]
            let huddle_browser =
                Arc::new(std::sync::Mutex::new(user_settings.huddle_browser.clone()));
            handle.manage(AppState {
                renderer: renderer.clone(),
                notif_mgr: notif_mgr.clone(),
                data_dir: data_dir.clone(),
                zoom_level: zoom_level.clone(),
                graphics_mode,
                theme_preference: theme_preference.clone(),
                auto_check_updates: Arc::new(AtomicBool::new(user_settings.auto_check_updates)),
                last_update_check_unix: Arc::new(AtomicI64::new(
                    user_settings.last_update_check_unix,
                )),
                #[cfg(target_os = "linux")]
                permission_broker: permission_broker.clone(),
                #[cfg(target_os = "linux")]
                media_activity: media_activity.clone(),
                #[cfg(target_os = "linux")]
                huddle_browser: huddle_browser.clone(),
            });

            // --- App menu: Slack-desktop-style (File/Edit/View/History/Window/
            // Help) with the Slackinux extras (Account, Graphics) kept too. ---
            let quit_item = MenuItemBuilder::with_id("quit", "Quit")
                .accelerator("CmdOrCtrl+Q")
                .build(app)?;
            let edit_undo = MenuItemBuilder::with_id("edit_undo", "Undo")
                .accelerator("CmdOrCtrl+Z")
                .build(app)?;
            let edit_redo = MenuItemBuilder::with_id("edit_redo", "Redo")
                .accelerator("CmdOrCtrl+Shift+Z")
                .build(app)?;
            let edit_cut = MenuItemBuilder::with_id("edit_cut", "Cut")
                .accelerator("CmdOrCtrl+X")
                .build(app)?;
            let edit_copy = MenuItemBuilder::with_id("edit_copy", "Copy")
                .accelerator("CmdOrCtrl+C")
                .build(app)?;
            let edit_paste = MenuItemBuilder::with_id("edit_paste", "Paste")
                .accelerator("CmdOrCtrl+V")
                .build(app)?;
            let edit_select_all = MenuItemBuilder::with_id("edit_select_all", "Select All")
                .accelerator("CmdOrCtrl+A")
                .build(app)?;
            let reload = MenuItemBuilder::with_id("reload", "Reload")
                .accelerator("CmdOrCtrl+R")
                .build(app)?;
            let zoom_in = MenuItemBuilder::with_id("zoom_in", "Zoom In")
                .accelerator("CmdOrCtrl+Plus")
                .build(app)?;
            let zoom_out = MenuItemBuilder::with_id("zoom_out", "Zoom Out")
                .accelerator("CmdOrCtrl+-")
                .build(app)?;
            let zoom_reset = MenuItemBuilder::with_id("zoom_reset", "Actual Size")
                .accelerator("CmdOrCtrl+0")
                .build(app)?;
            let fullscreen =
                MenuItemBuilder::with_id("fullscreen", "Toggle Fullscreen")
                    .accelerator("F11")
                    .build(app)?;
            let history_back = MenuItemBuilder::with_id("history_back", "Back")
                .accelerator("Alt+Left")
                .build(app)?;
            let history_forward = MenuItemBuilder::with_id("history_forward", "Forward")
                .accelerator("Alt+Right")
                .build(app)?;
            let login_browser =
                MenuItemBuilder::with_id("login_browser", "Sign In with Browser…").build(app)?;
            let login_in_app =
                MenuItemBuilder::with_id("login_in_app", "Sign In in This Window…").build(app)?;
            let start_on_login = tauri::menu::CheckMenuItemBuilder::with_id(
                "start_on_login",
                "Start on Login",
            )
            .checked(desktop::starts_on_login())
            .build(app)?;
            let dnd_toggle = tauri::menu::CheckMenuItemBuilder::with_id(
                "dnd_toggle",
                "Do Not Disturb",
            )
            .checked(user_settings.dnd)
            .accelerator("CmdOrCtrl+D")
            .build(app)?;
            let clear_cache = MenuItemBuilder::with_id("clear_cache", "Clear Cache & Restart")
                .build(app)?;
            let check_updates =
                MenuItemBuilder::with_id("check_updates", "Check for Updates…").build(app)?;
            let auto_updates = tauri::menu::CheckMenuItemBuilder::with_id(
                "auto_updates",
                "Check Automatically",
            )
            .checked(user_settings.auto_check_updates)
            .build(app)?;
            let release_notes =
                MenuItemBuilder::with_id("release_notes", "Release Notes").build(app)?;
            let open_logs =
                MenuItemBuilder::with_id("open_logs", "Open Log Folder").build(app)?;
            let copy_diagnostics =
                MenuItemBuilder::with_id("copy_diagnostics", "Copy Diagnostic Info").build(app)?;
            #[cfg(target_os = "linux")]
            let huddle_diagnostic = MenuItemBuilder::with_id(
                "huddle_diagnostic",
                "Huddle Compatibility Check…",
            )
            .build(app)?;
            let report_issue =
                MenuItemBuilder::with_id("report_issue", "Report an Issue…").build(app)?;
            let diagnostics_menu = {
                let mut builder = SubmenuBuilder::new(app, "Diagnostics")
                    .item(&open_logs)
                    .item(&copy_diagnostics);
                #[cfg(target_os = "linux")]
                {
                    builder = builder.item(&huddle_diagnostic);
                }
                builder.separator().item(&report_issue).build()?
            };
            let about = MenuItemBuilder::with_id("about", "About Slackinux").build(app)?;
            let win_minimize = MenuItemBuilder::with_id("win_minimize", "Minimize")
                .accelerator("CmdOrCtrl+M")
                .build(app)?;
            let win_maximize =
                MenuItemBuilder::with_id("win_maximize", "Maximize / Restore").build(app)?;

            let theme_menu = {
                use tauri::menu::CheckMenuItemBuilder;
                let theme_system = CheckMenuItemBuilder::with_id("theme_system", "System")
                    .checked(user_settings.theme_preference == settings::ThemePreference::System)
                    .build(app)?;
                let theme_light = CheckMenuItemBuilder::with_id("theme_light", "Light")
                    .checked(user_settings.theme_preference == settings::ThemePreference::Light)
                    .build(app)?;
                let theme_dark = CheckMenuItemBuilder::with_id("theme_dark", "Dark")
                    .checked(user_settings.theme_preference == settings::ThemePreference::Dark)
                    .build(app)?;
                SubmenuBuilder::with_id(app, "theme", "Theme")
                    .item(&theme_system)
                    .item(&theme_light)
                    .item(&theme_dark)
                    .build()?
            };

            #[cfg(target_os = "linux")]
            let graphics_menu = {
                use tauri::menu::CheckMenuItemBuilder;
                let gpu_auto = CheckMenuItemBuilder::with_id("gpu_auto", "Automatic")
                    .checked(user_settings.graphics_mode == settings::GraphicsMode::Automatic)
                    .build(app)?;
                let gpu_efficient =
                    CheckMenuItemBuilder::with_id("gpu_efficient", "Efficient (Integrated GPU)")
                        .checked(user_settings.graphics_mode == settings::GraphicsMode::Efficient)
                        .build(app)?;
                let gpu_performance =
                    CheckMenuItemBuilder::with_id("gpu_performance", "Performance (Discrete GPU)")
                        .checked(user_settings.graphics_mode == settings::GraphicsMode::Performance)
                        .build(app)?;
                let gpu_compatibility = CheckMenuItemBuilder::with_id(
                    "gpu_compatibility",
                    "Compatibility (no DMABUF)",
                )
                .checked(user_settings.graphics_mode == settings::GraphicsMode::Compatibility)
                .build(app)?;
                let gpu_software = CheckMenuItemBuilder::with_id("gpu_software", "Software")
                    .checked(user_settings.graphics_mode == settings::GraphicsMode::Software)
                    .build(app)?;
                let gpu_reset = MenuItemBuilder::with_id(
                    "gpu_reset",
                    "Reset Graphics Troubleshooting",
                )
                .build(app)?;
                let gpu_restart = MenuItemBuilder::with_id(
                    "gpu_restart",
                    "Restart to Apply Graphics Changes",
                )
                .build(app)?;
                SubmenuBuilder::with_id(app, "graphics", "Graphics")
                    .item(&gpu_auto)
                    .item(&gpu_efficient)
                    .item(&gpu_performance)
                    .item(&gpu_compatibility)
                    .item(&gpu_software)
                    .separator()
                    .item(&gpu_reset)
                    .item(&gpu_restart)
                    .build()?
            };

            #[cfg(target_os = "linux")]
            let media_menu = {
                let reset_media = MenuItemBuilder::with_id(
                    "reset_media_permissions",
                    "Reset Media & Notification Permissions",
                )
                .build(app)?;
                let huddle_browser = MenuItemBuilder::with_id(
                    "open_huddle_in_browser",
                    "Open Huddle in Browser…",
                )
                .build(app)?;
                SubmenuBuilder::with_id(app, "media", "Media")
                    .item(&reset_media)
                    .separator()
                    .item(&huddle_browser)
                    .build()?
            };

            let file_menu = SubmenuBuilder::new(app, "File")
                .item(&quit_item)
                .build()?;

            let edit_menu = SubmenuBuilder::new(app, "Edit")
                .item(&edit_undo)
                .item(&edit_redo)
                .separator()
                .item(&edit_cut)
                .item(&edit_copy)
                .item(&edit_paste)
                .separator()
                .item(&edit_select_all)
                .build()?;

            let view_menu = SubmenuBuilder::new(app, "View")
                .item(&zoom_in)
                .item(&zoom_out)
                .item(&zoom_reset)
                .separator()
                .item(&reload)
                .item(&fullscreen)
                .build()?;

            let history_menu = SubmenuBuilder::new(app, "History")
                .item(&history_back)
                .item(&history_forward)
                .build()?;

            let window_menu = SubmenuBuilder::new(app, "Window")
                .item(&win_minimize)
                .item(&win_maximize)
                .build()?;

            let help_menu = SubmenuBuilder::new(app, "Help")
                .item(&check_updates)
                .item(&auto_updates)
                .item(&release_notes)
                .separator()
                .item(&diagnostics_menu)
                .item(&about)
                .build()?;

            let account_menu = SubmenuBuilder::with_id(app, "account", "Account")
                .item(&login_browser)
                .item(&login_in_app)
                .separator()
                .item(&dnd_toggle)
                .item(&start_on_login)
                .item(&clear_cache)
                .build()?;

            let menu = MenuBuilder::new(app)
                .item(&file_menu)
                .item(&edit_menu)
                .item(&view_menu)
                .item(&history_menu)
                .item(&window_menu)
                .item(&theme_menu)
                .item(&help_menu)
                .build()?;
            app.set_menu(menu)?;

            // Slackinux extras go after Help so the primary Slack menu keeps its
            // standard shape.
            if let Some(menu) = app.menu() {
                #[cfg(target_os = "linux")]
                menu.append(&graphics_menu)?;
                #[cfg(target_os = "linux")]
                menu.append(&media_menu)?;
                menu.append(&account_menu)?;
            }

            // --- Close to tray ---
            let window_clone = window.clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window_clone.hide();
                }
            });

            // --- Apply saved zoom ---
            let saved_zoom = f64::from(user_settings.zoom_level) / 10.0;
            let _ = renderer.set_zoom_level(saved_zoom);
            info!("zoom: {saved_zoom:.1}x (saved)");

            // --- Navigation ---
            let initial_url = deep_links::slack_url_from_args(&env::args().collect::<Vec<_>>())
                .unwrap_or(slack_url);
            info!("navigating to Slack URL");
            renderer.navigate(initial_url.as_str())?;
            let args = env::args().collect::<Vec<_>>();
            handle_sign_in_args(&handle, &args);
            drain_pending_slack_links(&handle);

            // `--hidden` is how the start-on-login entry opens to the tray.
            if !args.iter().any(|arg| arg == "--hidden") {
                window.show().map_err(AppError::Tauri)?;
            }

            updates::schedule_startup_check(app.handle().clone());

            info!("webview created successfully");
            Ok(())
        })
        .on_menu_event(move |app, event| {
            let id = event.id().as_ref();
            match id {
                "edit_undo" | "edit_redo" | "edit_cut" | "edit_copy" | "edit_paste"
                | "edit_select_all" => {
                    let state = app.state::<AppState>();
                    let cmd = match id {
                        "edit_undo" => "undo",
                        "edit_redo" => "redo",
                        "edit_cut" => "cut",
                        "edit_copy" => "copy",
                        "edit_paste" => "paste",
                        _ => "selectAll",
                    };
                    let _ = state.renderer.eval(&format!(
                        "document.execCommand('{cmd}')"
                    ));
                }
                "history_back" => {
                    let state = app.state::<AppState>();
                    let _ = state.renderer.eval("history.back()");
                }
                "history_forward" => {
                    let state = app.state::<AppState>();
                    let _ = state.renderer.eval("history.forward()");
                }
                "fullscreen" => {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.set_fullscreen(!window.is_fullscreen().unwrap_or(false));
                    }
                }
                "quit" => {
                    app.exit(0);
                }
                "reload" => {
                    let state = app.state::<AppState>();
                    let _ = state.renderer.reload();
                }
                "zoom_in" | "zoom_out" | "zoom_reset" => {
                    let current = zoom_level_menu.load(Ordering::Relaxed);
                    let new_level = match id {
                        "zoom_in" => current.saturating_add(1).min(30),
                        "zoom_out" => current.saturating_sub(1).max(3),
                        "zoom_reset" => 10,
                        _ => current,
                    };
                    zoom_level_menu.store(new_level, Ordering::Relaxed);
                    let level = f64::from(new_level) / 10.0;
                    let state = app.state::<AppState>();
                    let _ = state.renderer.set_zoom_level(level);
                    state.settings().save(&state.data_dir);
                    info!("zoom: {level:.1}x");
                }
                "login_browser" => {
                    sign_in::start_browser_sign_in(app);
                }
                "start_on_login" => {
                    let enabled = !desktop::starts_on_login();
                    if let Err(err) = desktop::set_start_on_login(enabled) {
                        error!("could not change start on login: {err}");
                    }
                    set_start_on_login_check(app);
                }
                "login_in_app" => {
                    let state = app.state::<AppState>();
                    info!("opening Slack sign-in in the app");
                    if let Err(err) = state.renderer.navigate("https://app.slack.com/signin") {
                        use tauri_plugin_dialog::DialogExt;
                        error!("failed to open in-app Slack sign-in: {err}");
                        app.dialog()
                            .message(format!("Slackinux could not open Slack sign-in.\n\n{err}"))
                            .title("Slackinux — Sign In")
                            .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                            .show(|_| {});
                    }
                }
                "check_updates" => {
                    updates::check_for_updates(app.clone(), updates::UpdateCheckReason::Manual);
                }
                "auto_updates" => {
                    let state = app.state::<AppState>();
                    let enabled = !state.auto_check_updates.load(Ordering::Relaxed);
                    state.auto_check_updates.store(enabled, Ordering::Relaxed);
                    state.settings().save(&state.data_dir);
                    info!("automatic update checks: {enabled}");
                }
                "release_notes" => {
                    if let Err(err) =
                        crate::portal::open_uri("https://github.com/Knownassa/Slackinux/releases")
                    {
                        error!("failed to open release notes: {err}");
                    }
                }
                "open_logs" => diagnostics::open_log_folder(app),
                "copy_diagnostics" => diagnostics::copy_support_report(app),
                "report_issue" => diagnostics::report_issue(app),
                #[cfg(target_os = "linux")]
                "huddle_diagnostic" => {
                    let app = app.clone();
                    run_huddle_diagnostic(&app);
                }
                "dnd_toggle" => {
                    let state = app.state::<AppState>();
                    let dnd = !state.notif_mgr.is_dnd();
                    state.notif_mgr.set_dnd(dnd);
                    state.settings().save(&state.data_dir);
                }
                "clear_cache" => {
                    let state = app.state::<AppState>();
                    let _ = state.renderer.clear_cache();
                    restart_app(app);
                }
                "reset_media_permissions" => {
                    use tauri_plugin_dialog::DialogExt;
                    let state = app.state::<AppState>();
                    state.permission_broker.reset_all();
                    info!("media and notification permissions reset");
                    app.dialog()
                        .message(
                            "All camera, microphone, screen-sharing and notification \
                             permissions have been reset.\n\nSlackinux will ask again the \
                             next time they are requested.",
                        )
                        .title("Slackinux — Media Permissions")
                        .kind(tauri_plugin_dialog::MessageDialogKind::Info)
                        .show(|_| {});
                }
                "open_huddle_in_browser" => {
                    use tauri_plugin_dialog::DialogExt;
                    let state = app.state::<AppState>();
                    let configured = state.huddle_browser.lock().unwrap().clone();
                    match huddle_browser::resolve_browser(configured.as_deref()) {
                        Some((browser, kind)) => {
                            let url = huddle_browser::huddle_launch_url();
                            info!("opening Huddle in {}: {}", kind.name(), browser.display());
                            if let Err(error) = huddle_browser::open_in_browser(&browser, &url) {
                                error!("could not open Huddle in browser: {error}");
                                app.dialog()
                                    .message(format!(
                                        "Could not open the Huddle in {}. Please open \
                                         https://app.slack.com/huddle/new manually.\n\n{error}",
                                        kind.name()
                                    ))
                                    .title("Slackinux — Huddle")
                                    .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                                    .show(|_| {});
                            }
                        }
                        None => {
                            info!("open Huddle in browser: no supported browser found");
                            app.dialog()
                                .message(
                                    "No supported browser was found on PATH.\n\nInstall \
                                     Google Chrome, Chromium, or Brave, then try again.",
                                )
                                .title("Slackinux — Huddle")
                                .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                                .show(|_| {});
                        }
                    }
                }
                "gpu_auto"
                | "gpu_efficient"
                | "gpu_performance"
                | "gpu_compatibility"
                | "gpu_software" => {
                    use tauri_plugin_dialog::DialogExt;
                    let state = app.state::<AppState>();
                    let mode = match id {
                        "gpu_auto" => settings::GraphicsMode::Automatic,
                        "gpu_efficient" => settings::GraphicsMode::Efficient,
                        "gpu_performance" => settings::GraphicsMode::Performance,
                        "gpu_compatibility" => settings::GraphicsMode::Compatibility,
                        _ => settings::GraphicsMode::Software,
                    };
                    *state.graphics_mode.lock().unwrap() = mode;
                    state.settings().save(&state.data_dir);
                    set_graphics_checks(app, mode);
                    info!("graphics mode: {mode} (applies after restart)");
                    app.dialog()
                        .message(format!(
                            "Graphics mode set to {mode}.\n\nIt takes effect on the next \
                             launch of Slackinux."
                        ))
                        .title("Slackinux — Graphics")
                        .kind(tauri_plugin_dialog::MessageDialogKind::Info)
                        .show(|_| {});
                }
                "gpu_reset" => {
                    use tauri_plugin_dialog::DialogExt;
                    let state = app.state::<AppState>();
                    gpu::reset_troubleshooting(&state.data_dir);
                    info!("graphics troubleshooting state cleared");
                    app.dialog()
                        .message(
                            "Cleared the per-device crash-recovery state.\n\nSlackinux will \
                             start fresh on the next launch.",
                        )
                        .title("Slackinux — Graphics")
                        .kind(tauri_plugin_dialog::MessageDialogKind::Info)
                        .show(|_| {});
                }
                "theme_system" | "theme_light" | "theme_dark" => {
                    let preference = match id {
                        "theme_light" => settings::ThemePreference::Light,
                        "theme_dark" => settings::ThemePreference::Dark,
                        _ => settings::ThemePreference::System,
                    };
                    let state = app.state::<AppState>();
                    *state.theme_preference.lock().unwrap() = preference;
                    state.settings().save(&state.data_dir);
                    set_theme_checks(app, preference);
                    if let Some(window) = app.get_webview_window("main") {
                        #[cfg(target_os = "linux")]
                        theme::set_theme(&window, preference);
                    }
                    info!("theme preference: {preference}");
                }
                "gpu_restart" => {
                    restart_app(app);
                }
                "tray_show" => {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                }
                "tray_quit" => {
                    app.exit(0);
                }
                "about" => {
                    use tauri_plugin_dialog::DialogExt;
                    app.dialog()
                        .message(format!(
                            "Slackinux v{version}\n\nAn unofficial, resource-conscious \
                             Linux desktop shell for Slack Web.\n\nBuilt with Tauri 2 + WebKitGTK.\n\n\
                             Published by Knownassa.\n\nNot affiliated with or endorsed by Slack Technologies."
                        ))
                        .title("About Slackinux")
                        .kind(tauri_plugin_dialog::MessageDialogKind::Info)
                        .show(|_| {});
                }
                "win_minimize" => {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.minimize();
                    }
                }
                "win_maximize" => {
                    if let Some(window) = app.get_webview_window("main") {
                        if window.is_maximized().unwrap_or(false) {
                            let _ = window.unmaximize();
                        } else {
                            let _ = window.maximize();
                        }
                    }
                }
                _ => {}
            }
        })
        .run(tauri::generate_context!())
        .unwrap_or_else(|e| {
            error!("application error: {e}");
            std::process::exit(1);
        });

    Ok(())
}

#[cfg(target_os = "linux")]
extern "C" {
    fn webkit_get_major_version() -> u32;
    fn webkit_get_minor_version() -> u32;
    fn webkit_get_micro_version() -> u32;
}

#[cfg(target_os = "linux")]
fn log_webkit_version() {
    unsafe {
        let major = webkit_get_major_version();
        let minor = webkit_get_minor_version();
        let micro = webkit_get_micro_version();
        info!("WebKitGTK: {major}.{minor}.{micro}");
        info!("WebRTC: available via WebKitGTK settings");
    }
}

#[cfg(target_os = "linux")]
fn log_media_capabilities() {
    info!("PipeWire: {}", detect_pipewire());
    info!("Portal: {}", detect_portal());
}

#[cfg(target_os = "linux")]
fn detect_pipewire() -> &'static str {
    let pw_check = std::process::Command::new("pw-cli")
        .arg("info")
        .output()
        .is_ok();
    if pw_check {
        return "available";
    }
    let pa_check = std::process::Command::new("pactl")
        .arg("info")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.contains("PipeWire"))
        .unwrap_or(false);
    if pa_check {
        "available"
    } else {
        "not detected"
    }
}

#[cfg(target_os = "linux")]
fn detect_portal() -> &'static str {
    let portal = env::var("XDG_DESKTOP_PORTAL").unwrap_or_default();
    if !portal.is_empty() {
        return "available";
    }
    let has_dbus = std::process::Command::new("dbus-send")
        .args([
            "--session",
            "--dest=org.freedesktop.portal.Desktop",
            "--type=method_call",
            "--print-reply",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.DBus.Peer.Ping",
        ])
        .output();
    if has_dbus.is_ok() {
        "available"
    } else {
        "not detected"
    }
}

#[cfg(target_os = "linux")]
fn run_huddle_diagnostic(app: &tauri::AppHandle) {
    use tauri_plugin_dialog::DialogExt;
    let app = app.clone();
    let state = app.state::<AppState>();
    let mut report = huddles::probe_environment();
    let renderer = state.renderer.clone();
    info!("Huddle diagnostic: initial probe complete");
    renderer.probe_media_codecs(Box::new(move |codec_payload| {
        huddles::apply_codec_results(&mut report, codec_payload.as_deref());
        let summary = huddles::describe(&report);
        info!("Huddle diagnostic: {}", report.classify().label());
        app.dialog()
            .message(format!("{summary}\n\nNo Slack messages, cookies, tokens, or workspace content are included."))
            .title(format!("Huddle Compatibility — {}", report.classify().label()))
            .kind(tauri_plugin_dialog::MessageDialogKind::Info)
            .show(|_| {});
    }));
}

fn parse_unread_count(title: &str) -> u32 {
    let title = title.trim();
    if title.starts_with('(') {
        if let Some(end) = title.find(')') {
            return title[1..end].parse().unwrap_or(0);
        }
    }
    0
}

fn handle_slack_launch_args(app: &tauri::AppHandle, args: &[String]) {
    let links = args
        .iter()
        .filter(|arg| arg.starts_with("slack:"))
        .cloned()
        .collect::<Vec<_>>();
    if links.is_empty() {
        return;
    }
    if app.try_state::<AppState>().is_none() {
        warn!("Slack link arrived before the renderer was ready; queued it");
        PENDING_SLACK_LINKS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(links);
        return;
    }
    open_slack_links(app, &links);
}

/// Redeems any browser sign-in link among `args`.
fn handle_sign_in_args(app: &tauri::AppHandle, args: &[String]) {
    #[cfg(target_os = "linux")]
    for login in args.iter().filter_map(|arg| sign_in::parse_magic_link(arg)) {
        sign_in::handle_magic_login(app, login);
    }
}

fn open_slack_links(app: &tauri::AppHandle, links: &[String]) {
    handle_sign_in_args(app, links);
    if let Some(url) = deep_links::slack_url_from_args(links) {
        info!("opening Slack deep link in Slackinux");
        if let Err(err) = app.state::<AppState>().renderer.navigate(url.as_str()) {
            error!("failed to open Slack deep link: {err}");
        }
    }
}

fn drain_pending_slack_links(app: &tauri::AppHandle) {
    let Some(pending) = PENDING_SLACK_LINKS.get() else {
        return;
    };
    let links = std::mem::take(
        &mut *pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    if links.is_empty() {
        return;
    }
    info!("processing {} queued Slack link(s)", links.len());
    open_slack_links(app, &links);
}

/// Spawn the stable AppImage path (when present), then let the child wait for
/// this single-instance process to exit before creating GTK/WebKit objects.
pub(crate) fn restart_app(app: &tauri::AppHandle) {
    let executable = std::env::var_os("APPIMAGE")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_exe().ok());
    let Some(executable) = executable else {
        show_restart_error(app, "could not determine the executable");
        return;
    };
    if let Err(error) = std::process::Command::new(executable)
        .arg("--restart-after-pid")
        .arg(std::process::id().to_string())
        .spawn()
    {
        show_restart_error(app, &error.to_string());
        return;
    }

    let app = app.clone();
    std::thread::spawn(move || {
        // Give asynchronous cache writes and the new AppImage process time to
        // initialize before the old single-instance owner exits.
        std::thread::sleep(std::time::Duration::from_millis(800));
        app.exit(0);
    });
}

fn show_restart_error(app: &tauri::AppHandle, error: &str) {
    use tauri_plugin_dialog::DialogExt;
    error!("restart failed: {error}");
    app.dialog()
        .message(format!(
            "Slackinux could not restart automatically.\n\n{error}\n\nQuit and open Slackinux again to apply the change."
        ))
        .title("Slackinux — Restart Failed")
        .kind(tauri_plugin_dialog::MessageDialogKind::Error)
        .show(|_| {});
}

fn wait_for_restart_parent() {
    let args = std::env::args().collect::<Vec<_>>();
    let Some(index) = args.iter().position(|arg| arg == "--restart-after-pid") else {
        return;
    };
    let Some(pid) = args
        .get(index + 1)
        .and_then(|value| value.parse::<u32>().ok())
    else {
        return;
    };
    let process = std::path::PathBuf::from(format!("/proc/{pid}"));
    for _ in 0..100 {
        if !process.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Shows what the autostart folder really holds.
fn set_start_on_login_check(app: &tauri::AppHandle) {
    use tauri::menu::MenuItemKind;
    let Some(MenuItemKind::Submenu(account)) = app.menu().and_then(|menu| menu.get("account"))
    else {
        return;
    };
    if let Some(MenuItemKind::Check(item)) = account.get("start_on_login") {
        let _ = item.set_checked(desktop::starts_on_login());
    }
}

/// Keeps the Graphics menu check items consistent with the chosen mode.
fn set_graphics_checks(app: &tauri::AppHandle, mode: settings::GraphicsMode) {
    use tauri::menu::MenuItemKind;
    let Some(menu) = app.menu() else {
        return;
    };
    let Some(MenuItemKind::Submenu(graphics)) = menu.get("graphics") else {
        return;
    };
    let states = [
        ("gpu_auto", mode == settings::GraphicsMode::Automatic),
        ("gpu_efficient", mode == settings::GraphicsMode::Efficient),
        (
            "gpu_performance",
            mode == settings::GraphicsMode::Performance,
        ),
        (
            "gpu_compatibility",
            mode == settings::GraphicsMode::Compatibility,
        ),
        ("gpu_software", mode == settings::GraphicsMode::Software),
    ];
    for (id, checked) in states {
        if let Some(MenuItemKind::Check(item)) = graphics.get(id) {
            let _ = item.set_checked(checked);
        }
    }
}

/// Keeps the Theme menu check items mutually exclusive.
fn set_theme_checks(app: &tauri::AppHandle, pref: settings::ThemePreference) {
    use tauri::menu::MenuItemKind;
    let Some(menu) = app.menu() else {
        return;
    };
    let Some(MenuItemKind::Submenu(theme)) = menu.get("theme") else {
        return;
    };
    let states = [
        ("theme_system", pref == settings::ThemePreference::System),
        ("theme_light", pref == settings::ThemePreference::Light),
        ("theme_dark", pref == settings::ThemePreference::Dark),
    ];
    for (id, checked) in states {
        if let Some(MenuItemKind::Check(item)) = theme.get(id) {
            let _ = item.set_checked(checked);
        }
    }
}

fn redact_path(path: &str) -> String {
    let home = env::var("HOME").unwrap_or_else(|_| "/home".into());
    path.replace(&home, "~")
}

fn migrate_legacy_data_dir(data_dir: &std::path::Path) {
    // Historical identifiers that may have left data behind.
    let legacy_ids = ["com.swiftwire.app", "com.swiftwire.desktop"];
    let Some(parent) = data_dir.parent() else {
        return;
    };
    for id in legacy_ids {
        let legacy = parent.join(id);
        if legacy == data_dir || !legacy.is_dir() {
            continue;
        }

        let new_settings = data_dir.join("settings.json");
        let old_settings = legacy.join("settings.json");
        if !new_settings.exists() && old_settings.exists() {
            if let Ok(content) = std::fs::read_to_string(&old_settings) {
                let _ = std::fs::write(&new_settings, content);
                info!("migrated settings from legacy data dir {id}");
            }
        }

        let new_downloads = data_dir.join("downloads");
        let old_downloads = legacy.join("downloads");
        if !new_downloads.exists()
            && old_downloads.exists()
            && std::fs::rename(&old_downloads, &new_downloads).is_ok()
        {
            info!("migrated downloads from legacy data dir {id}");
        }
    }
}
