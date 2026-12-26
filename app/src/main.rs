// data-icon="yaiol:media-downloader"
// ⚠ NO HARDCODED UI STRINGS IN THIS FILE.
//   Every string a user can read - text, title, aria-label - MUST go through the t() lookup, and
//   the key MUST be a string literal at the call site. Add the key to locales/en.json, then
//   translate, sort and audit every language with the i18n scripts. Never paste translations by hand.

mod backup;
mod catalog;
mod converters;
mod downloads;
mod i18n;
mod links;
mod manager;
mod player;
mod settings;
mod site;
mod tools;
mod window_accent;
mod window_menu;

use catalog::{UisAppHeader, UisAppTab, UisBarWindow, UisIcoBrushCleaning, UisIcoGithub, UisBtnNews, UisBtnUpdate, UisNewsLoader, UisStgView, news};
use dioxus::prelude::*;
use downloads::Downloads;
use dioxus_free_icons::{
    Icon,
    icons::ld_icons::{LdTag, LdCircleHelp, LdFolder, LdFolderOpen, LdGauge, LdLoader, LdMusic, LdPlug, LdPlus, LdSettings, LdUnplug, LdVideo, LdVolume2},
};

const CSS: [&str; 8] = [
    include_str!("../assets/uis-colors.css"),
    include_str!("../assets/uis-app.css"),
    include_str!("../assets/uis-bar-window.css"),
    include_str!("../assets/uis-listview.css"),
    include_str!("../assets/uis-lvw-editor.css"),
    include_str!("../assets/uis-fld-labelled.css"),
    include_str!("../assets/uis-sld.css"),
    include_str!("../assets/app.css"),
];

// ─── App identity - single source of truth: Cargo.toml (see build.rs) ───────────────────────────
const APP_NAME: &str = env!("YAIOL_PRODUCT_NAME");
const APP_ID: &str = env!("CARGO_PKG_NAME");
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// This build's identity, `<version>.<counter>`, as ONE contiguous string that survives into the
/// executable. The apps-cockpit finds it by its `yaiol-build:` prefix to tell a buffered build from
/// the release it follows - the counter cannot ride in Cargo's three-part version, and `dx bundle`
/// writes its own Windows version resource, so this is the one channel that is entirely ours.
/// ⚠ keep it a single `concat!` of literals, and read it through `black_box` (as
/// app_version_build does). A plain `BUILD_ID["yaiol-build:".len()..]` is constant-folded and the
/// optimiser keeps only the suffix - the PREFIX the cockpit searches for disappears from the exe and
/// every build reads as the bare release (found 2026-10-12 by grepping the staged exe).
const BUILD_ID: &str = concat!("yaiol-build:", env!("YAIOL_BUILD_ID"));

/// The full build identity shown to the user: the release version plus the build counter (the 4th
/// segment a buffered commit bumps), or just the release version on a clean build.
/// ⚠ DISPLAY ONLY. The release version (`CARGO_PKG_VERSION`) stays plain three-part semver
/// and must not absorb the counter: an update check compares it against the published version, and
/// four parts is not semver.
fn app_version_build() -> String {
    let full = std::hint::black_box(BUILD_ID);
    let id = &full["yaiol-build:".len()..];
    id.strip_suffix(".0").unwrap_or(id).to_owned()
}

/// The window has no system frame: the app draws its own bar (`UisBarWindow`), which moves it and holds the three
/// window buttons. The system still resizes it from its edges, and on Windows it keeps its shadow.
fn frameless(window: dioxus::desktop::WindowBuilder) -> dioxus::desktop::WindowBuilder {
    // Narrower than this the list, the player bar and the panel no longer fit side by side.
    let window = window.with_decorations(false).with_min_inner_size(dioxus::desktop::LogicalSize::new(640.0, 400.0));
    #[cfg(windows)]
    let window = {
        use dioxus::desktop::tao::platform::windows::WindowBuilderExtWindows;
        window.with_undecorated_shadow(true)
    };
    window
}

/// A window that opens at a known size and place. Only a debug build needs it written out: see main().
#[cfg(debug_assertions)]
fn explicit_placement(window: dioxus::desktop::WindowBuilder) -> dioxus::desktop::WindowBuilder {
    window
        .with_inner_size(dioxus::desktop::LogicalSize::new(1000.0, 700.0))
        .with_position(dioxus::desktop::LogicalPosition::new(120.0, 80.0))
}

#[cfg(not(debug_assertions))]
fn explicit_placement(window: dioxus::desktop::WindowBuilder) -> dioxus::desktop::WindowBuilder {
    window
}

fn main() {
    if let Some(dir) = settings::log_dir() {
        engine::log::init(
            &dir,
            APP_ID,
            &[
                ("app", APP_NAME.to_owned()),
                ("version", app_version_build()),
                ("build", if cfg!(debug_assertions) { "debug" } else { "release" }.to_owned()),
                ("system", format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)),
            ],
        );
        engine::log::install_panic_hook();
    }
    // ⚠ in a DEBUG build Dioxus writes the window's position and size to `window-state.json` in
    // the temp folder when the app ends and puts the window back there on the next launch - for EVERY
    // Dioxus app on the machine, from the one shared file. A session that ended while the window was
    // MINIMIZED saved (-32000, -32000) and a 200 px square, so the next `cargo run` opened off screen
    // at that size and could not be brought back. Dioxus restores only what the app did NOT set
    // explicitly, so a debug build sets both, here. A release build never restores anything.
    let window = frameless(explicit_placement(dioxus::desktop::WindowBuilder::new().with_title(APP_NAME)));

    dioxus::LaunchBuilder::desktop()
        .with_cfg(
            dioxus::desktop::Config::new()
                // ⚠ the browser's own right-click menu (Back, Reload, Save as, Print, Inspect) is
                // never offered. Dioxus keeps it in a debug build by default - which is how it reached the
                // list on 2026-10-13 - and an app that wants a context menu draws its own.
                .with_disable_context_menu(true)
                // The window library's own drop handling takes FILES only and refuses everything else, so a link dragged from a
                // browser never reached the page. Off, the page gets the ordinary drop events; the app takes no dropped file.
                .with_disable_drag_drop_handler(true)
                .with_window(window)
                .with_menu(None::<dioxus::desktop::muda::Menu>),
        )
        .launch(App);
}

#[component]
fn App() -> Element {
    let saved = use_hook(settings::load);
    let mut lang = use_signal(|| saved.lang.clone());
    let mut theme = use_signal(|| saved.theme.clone());
    let mut settings_open = use_signal(|| false);
    let mut add_clipboard = use_signal(|| 0u32);
    // Text dropped on the window that holds a link; the view adds it and empties this.
    let mut dropped = use_signal(String::new);
    // Which of the two lists the window shows: false = video, true = audio. A link is added to the one shown.
    let mut audio_list = use_signal(|| false);
    let mut clear_request = use_signal(|| 0u32);
    let can_clear = use_signal(|| false);
    // Which Settings tab is showing (and the one it opens on).
    let mut settings_tab = use_signal(String::new);
    // "Show news from yaiol": ONE switch per MACHINE, shared by every yaiol app (a small file in the yaiol
    // app-data folder), so it is read from there rather than from this app's own settings.
    let mut news_on = use_signal(|| news::read_state().enabled);
    // Settings are one signal shared with the view; the programs and the downloads are followed by ONE state made here.
    let mut settings = use_signal(|| saved.clone());
    // The link lists an import brought, for the view to take.
    let restore = use_signal(|| Option::<Vec<links::Saved>>::None);
    let run = tools::RunState::new();

    // The window bar shows maximize or restore: the window says which, and says so again whenever its size
    // changes (the bar's own button is one way among several: a snap, Win+Up, a double click).
    let mut maximized = use_signal(|| dioxus::desktop::window().is_maximized());
    // The bar is painted like the system's own title bars: the accent colour when the system colours them, and only
    // while this window is the active one (an inactive title bar is neutral). Read again each time the window comes
    // to the front, so a colour changed in the system's settings shows on return.
    let mut bar_colour = use_signal(window_accent::title_bar);
    dioxus::desktop::use_wry_event_handler(move |event, _| {
        if let dioxus::desktop::tao::event::Event::WindowEvent { event, .. } = event {
            match event {
                dioxus::desktop::WindowEvent::Resized(_) => {
                    let now = dioxus::desktop::window().is_maximized();
                    if *maximized.peek() != now {
                        maximized.set(now);
                    }
                }
                dioxus::desktop::WindowEvent::Focused(active) => {
                    let now = if *active { window_accent::title_bar() } else { None };
                    if *bar_colour.peek() != now {
                        bar_colour.set(now);
                    }
                }
                _ => {}
            }
        }
    });
    use_effect(move || {
        let script = match bar_colour() {
            Some(rgb) => {
                let (bgd, text, hov) = window_accent::bar_colours(rgb);
                format!("const s=document.documentElement.style; s.setProperty('--uis-win-bar-bgd','{bgd}'); s.setProperty('--uis-win-bar-text','{text}'); s.setProperty('--uis-win-bar-hov','{hov}');")
            }
            None => "const s=document.documentElement.style; s.removeProperty('--uis-win-bar-bgd'); s.removeProperty('--uis-win-bar-text'); s.removeProperty('--uis-win-bar-hov');".to_owned(),
        };
        let _ = document::eval(&script);
    });

    // <html> carries the language, its text direction and the theme: the catalog CSS keys off
    // `data-theme`, and a right-to-left language needs `dir` for the webview's own text engine.
    use_effect(move || {
        let code = lang();
        let dir = if engine::is_rtl(&code) { "rtl" } else { "ltr" };
        let _ = document::eval(&format!(
            "const r=document.documentElement; r.setAttribute('lang','{}'); r.setAttribute('dir','{dir}'); r.setAttribute('data-theme','{}');",
            code.replace('_', "-"),
            theme()
        ));
    });

    // Every change persists immediately, so leaving the settings page is plain navigation.
    use_effect(move || {
        let mut all = settings.read().clone();
        all.lang = lang();
        all.theme = theme();
        settings::save(&all);
    });

    let code = lang();
    let t = |key: &str| i18n::t(&code, key);
    let tip_help = t("tipHdrHelp");
    let tip_add = t("tipMainAdd");
    let (tip_video, tip_audio) = (t("lblMainVideo"), t("lblWorkAudio"));
    let tip_clear = t("tipMainClear");
    let (tip_bridge_on, tip_bridge_off, tip_bridge_checking) = (t("tipMainBridgeOn"), t("tipMainBridgeOff"), t("tipMainBridgeChecking"));
    let bridge = (run.bridge)();
    let tip_bridge = match bridge {
        engine::cookie_link::Bridge::On => tip_bridge_on,
        engine::cookie_link::Bridge::Off => tip_bridge_off,
        engine::cookie_link::Bridge::Checking => tip_bridge_checking,
    };
    let tip_settings = t("tipHdrSettings");
    let (tip_minimize, tip_maximize, tip_restore, tip_close) = (t("tipWinMinimize"), t("tipWinMaximize"), t("tipWinRestore"), t("tipWinClose"));
    let tab_video = t("tabStgVideo");
    let tab_audio = t("tabStgAudio");
    let tab_tags = t("tabStgTags");
    let tab_destinations = t("tabStgDestinations");
    let tab_network = t("tabStgNetwork");
    let (lbl_tag, msg_tag) = (t("lblStgTag"), t("msgStgTagExplain"));
    let (lbl_link, msg_link) = (t("lblStgLink"), t("msgStgLinkExplain"));
    let (lbl_suno, msg_suno) = (t("lblStgSunoId"), t("msgStgSunoIdExplain"));
    let (lbl_url_tag, msg_url_tag) = (t("lblStgUrlTag"), t("msgStgUrlTagExplain"));
    let (lbl_login, msg_login) = (t("lblStgLogin"), t("msgStgLoginExplain"));
    let (lbl_cookies, msg_cookies, btn_browse) = (t("lblStgCookies"), t("msgStgCookiesExplain"), t("btnDstBrowse"));

    let version = app_version_build();
    // The app's own icon, shown at the start of the window bar: the file the executable carries, as a page picture.
    let app_icon = use_hook(|| {
        use base64::{Engine, engine::general_purpose::STANDARD};
        format!("data:image/png;base64,{}", STANDARD.encode(include_bytes!("../assets/app.png")))
    });
    let help_url = site::site_url(APP_ID, &code, "help");
    let github_url = format!("https://github.com/yaiol/{APP_ID}");

    rsx! {
        for css in CSS {
            style { "{css}" }
        }
        div { class: "uis-app-root",
            // A link or an address dragged from a browser is added to the list shown, as the + button does.
            ondrop: move |e| {
                e.prevent_default();
                let data = e.data_transfer();
                let text = data.get_data("text/uri-list").filter(|s| !s.is_empty()).or_else(|| data.get_as_text()).unwrap_or_default();
                if text.contains("http://") || text.contains("https://") {
                    settings_open.set(false);
                    dropped.set(text);
                }
            },
            // A new version (first) and the yaiol news, in one dialog; what is shown is decided inside.
            UisNewsLoader { app_id: APP_ID, app_version: APP_VERSION, lang: lang() }
            UisBarWindow {
                app_name: APP_NAME,
                app_version: version.clone(),
                icon_src: app_icon,
                maximized: maximized(),
                tip_minimize,
                tip_maximize,
                tip_restore,
                tip_close,
                on_minimize: move |_| dioxus::desktop::window().set_minimized(true),
                on_maximize: move |_| dioxus::desktop::window().toggle_maximized(),
                on_close: move |_| {
                    // Frozen downloads left behind would never run again and would hold their files: stop them with the window.
                    if tools::RUNNER.is_paused(false) || tools::RUNNER.is_paused(true) {
                        tools::RUNNER.cancel_all();
                    }
                    dioxus::desktop::window().close();
                },
                on_drag: move |_| dioxus::desktop::window().drag(),
                on_menu: move |_| window_menu::show(),
                button {
                    class: if settings_open() { "uis-barh-window-btn uis-stg-toggle active" } else { "uis-barh-window-btn uis-stg-toggle" },
                    title: "{tip_settings}",
                    "aria-label": "{tip_settings}",
                    "aria-pressed": "{settings_open()}",
                    onclick: move |_| settings_open.toggle(),
                    Icon { width: 14, height: 14, icon: LdSettings }
                }
                button {
                    class: "uis-barh-window-btn",
                    title: "{tip_help}",
                    "aria-label": "{tip_help}",
                    onclick: move |_| {
                        let _ = open::that(&help_url);
                    },
                    Icon { width: 14, height: 14, icon: LdCircleHelp }
                }
                button {
                    class: "uis-barh-window-btn",
                    title: "GitHub",
                    "aria-label": "GitHub",
                    onclick: move |_| {
                        let _ = open::that(&github_url);
                    },
                    UisIcoGithub {}
                }
                // A newer version is out: the reminder, drawn only then; a click reopens the update card.
                UisBtnUpdate { lang: lang() }
                // yaiol has news for this app: the second reminder, drawn only then; a click reopens the announcements.
                UisBtnNews { lang: lang() }
            }
            // The name and the version are in the window bar, so the header holds the work buttons only.
            UisAppHeader { app_name: APP_NAME, app_version: version.clone(), bare: true,
                // The two lists, as the converters have their two views: video, then audio.
                div { class: "uis-barh-grp",
                    button {
                        class: if audio_list() { "uis-btn ico" } else { "uis-btn ico active" },
                        title: "{tip_video}",
                        "aria-label": "{tip_video}",
                        "aria-pressed": "{!audio_list()}",
                        onclick: move |_| {
                            settings_open.set(false);
                            audio_list.set(false);
                        },
                        Icon { width: 14, height: 14, icon: LdVideo }
                    }
                    button {
                        class: if audio_list() { "uis-btn ico active" } else { "uis-btn ico" },
                        title: "{tip_audio}",
                        "aria-label": "{tip_audio}",
                        "aria-pressed": "{audio_list()}",
                        onclick: move |_| {
                            settings_open.set(false);
                            audio_list.set(true);
                        },
                        Icon { width: 14, height: 14, icon: LdMusic }
                    }
                }
                div { class: "uis-barh-grp",
                    button {
                        class: "uis-btn ico",
                        title: "{tip_add}",
                        "aria-label": "{tip_add}",
                        onclick: move |_| {
                            settings_open.set(false);
                            add_clipboard += 1;
                        },
                        Icon { width: 14, height: 14, icon: LdPlus }
                    }
                    button {
                        class: "uis-btn ico",
                        title: "{tip_clear}",
                        "aria-label": "{tip_clear}",
                        disabled: !can_clear(),
                        onclick: move |_| clear_request += 1,
                        UisIcoBrushCleaning {}
                    }
                }
                // The state icon sits at the far end of the header, apart from the work buttons.
                span { class: "uis-bar-spacer" }
                // Is the browser extension that hands over fresh sign-in cookies there? Only shows the state: it has nothing to press.
                div { class: "uis-barh-grp",
                    span {
                        class: if bridge == engine::cookie_link::Bridge::On { "uis-btn ico active" } else { "uis-btn ico" },
                        title: "{tip_bridge}",
                        "aria-label": "{tip_bridge}",
                        match bridge {
                            engine::cookie_link::Bridge::On => rsx! { Icon { width: 14, height: 14, icon: LdPlug } },
                            engine::cookie_link::Bridge::Off => rsx! { Icon { width: 14, height: 14, icon: LdUnplug } },
                            engine::cookie_link::Bridge::Checking => rsx! { Icon { width: 14, height: 14, icon: LdLoader, class: "uis-spn" } },
                        }
                    }
                }
            }
            // .uis-app-main = the growable content region. It is also the anchor for any
            // content-scoped overlay (settings, file drop).
            div { class: "uis-app-main",
                if settings_open() {
                    UisStgView {
                        app_name: APP_NAME,
                        app_version: version.clone(),
                        lang: lang(),
                        theme: theme(),
                        on_set_lang: move |l| lang.set(l),
                        on_set_theme: move |th| theme.set(th),
                        on_close: move |_| settings_open.set(false),
                        general_extra: Some(rsx! {
                            tools::ToolsSetting { lang: lang() }
                            div { class: "uis-fld-labelled spaced",
                                label { class: "uis-chk-lbl",
                                    input {
                                        r#type: "checkbox",
                                        class: "uis-chk-box",
                                        checked: settings.read().login,
                                        onchange: move |e| settings.write().login = e.checked(),
                                    }
                                    "{lbl_login}"
                                }
                                p { class: "uis-hnt", "{msg_login}" }
                            }
                            div { class: "uis-fld-labelled spaced",
                                label { class: "uis-fld-labelled-label", "{lbl_cookies}" }
                                div { class: "uis-lvw-edit-row",
                                    input {
                                        class: "uis-txt",
                                        value: "{settings.read().cookies_file}",
                                        oninput: move |e| settings.write().cookies_file = e.value(),
                                    }
                                    button {
                                        class: "uis-btn",
                                        onclick: move |_| {
                                            let window = dioxus::desktop::window();
                                            spawn(async move {
                                                let picked = rfd::AsyncFileDialog::new().set_parent(&window.window).add_filter("cookies.txt", &["txt"]).pick_file().await;
                                                if let Some(file) = picked {
                                                    settings.write().cookies_file = file.path().display().to_string();
                                                }
                                            });
                                        },
                                        Icon { width: 14, height: 14, icon: LdFolderOpen }
                                        "{btn_browse}"
                                    }
                                }
                                p { class: "uis-hnt", "{msg_cookies}" }
                            }
                        }),
                        news: Some(news_on()),
                        on_set_news: move |on| {
                            news::set_enabled(on);
                            news_on.set(on);
                        },
                        backup: Some(rsx! {
                            backup::BackupSetting {
                                settings,
                                app_lang: lang,
                                theme,
                                restore,
                                busy: run.statuses.read().values().any(engine::runner::JobStatus::is_active),
                            }
                        }),
                        app_tabs: vec![
                            UisAppTab {
                                key: manager::PRESETS.to_owned(),
                                label: tab_video.clone(),
                                icon: rsx! { Icon { width: 14, height: 14, icon: LdVideo } },
                            },
                            UisAppTab {
                                key: manager::AUDIO.to_owned(),
                                label: tab_audio.clone(),
                                icon: rsx! { Icon { width: 14, height: 14, icon: LdVolume2 } },
                            },
                            UisAppTab {
                                key: manager::TAGS.to_owned(),
                                label: tab_tags.clone(),
                                icon: rsx! { Icon { width: 14, height: 14, icon: LdTag } },
                            },
                            UisAppTab {
                                key: manager::DESTINATIONS.to_owned(),
                                label: tab_destinations.clone(),
                                icon: rsx! { Icon { width: 14, height: 14, icon: LdFolder } },
                            },
                            UisAppTab {
                                key: manager::BANDWIDTH.to_owned(),
                                label: tab_network.clone(),
                                icon: rsx! { Icon { width: 14, height: 14, icon: LdGauge } },
                            },
                        ],
                        initial_tab: settings_tab(),
                        on_tab: move |key: String| settings_tab.set(key),
                        app_page: Some(rsx! {
                            if settings_tab() == manager::PRESETS {
                                manager::PresetEditor { settings, audio: false }
                            } else if settings_tab() == manager::AUDIO {
                                manager::PresetEditor { settings, audio: true }
                            } else if settings_tab() == manager::TAGS {
                                div { class: "uis-fld-labelled",
                                    label { class: "uis-chk-lbl",
                                        input {
                                            r#type: "checkbox",
                                            class: "uis-chk-box",
                                            checked: settings.read().tag,
                                            onchange: move |e| settings.write().tag = e.checked(),
                                        }
                                        "{lbl_tag}"
                                    }
                                    p { class: "uis-hnt", "{msg_tag}" }
                                }
                                div { class: "uis-fld-labelled spaced",
                                    label { class: "uis-chk-lbl",
                                        input {
                                            r#type: "checkbox",
                                            class: "uis-chk-box",
                                            checked: settings.read().link,
                                            onchange: move |e| settings.write().link = e.checked(),
                                        }
                                        "{lbl_link}"
                                    }
                                    p { class: "uis-hnt", "{msg_link}" }
                                }
                                div { class: "uis-fld-labelled spaced",
                                    label { class: "uis-chk-lbl",
                                        input {
                                            r#type: "checkbox",
                                            class: "uis-chk-box",
                                            checked: settings.read().url_tag,
                                            onchange: move |e| settings.write().url_tag = e.checked(),
                                        }
                                        "{lbl_url_tag}"
                                    }
                                    select {
                                        class: "uis-ddn-std",
                                        "aria-label": "{lbl_url_tag}",
                                        disabled: !settings.read().url_tag,
                                        value: settings.read().url_tag_name.name(),
                                        onchange: move |e| {
                                            if let Some(tag) = engine::aiid::UrlTag::ALL.into_iter().find(|t| t.name() == e.value()) {
                                                settings.write().url_tag_name = tag;
                                            }
                                        },
                                        for tag in engine::aiid::UrlTag::ALL {
                                            option { key: "{tag.name()}", value: tag.name(), selected: settings.read().url_tag_name == tag, {tag.name()} }
                                        }
                                    }
                                    p { class: "uis-hnt", "{msg_url_tag}" }
                                }
                                div { class: "uis-fld-labelled spaced",
                                    label { class: "uis-chk-lbl",
                                        input {
                                            r#type: "checkbox",
                                            class: "uis-chk-box",
                                            checked: settings.read().suno_id,
                                            onchange: move |e| settings.write().suno_id = e.checked(),
                                        }
                                        "{lbl_suno}"
                                    }
                                    p { class: "uis-hnt", "{msg_suno}" }
                                }
                            } else if settings_tab() == manager::DESTINATIONS {
                                manager::DestinationEditor { settings, audio: audio_list() }
                            } else if settings_tab() == manager::BANDWIDTH {
                                manager::BandwidthEditor { settings }
                            }
                        }),
                    }
                }
                Downloads {
                    settings,
                    run,
                    audio_list,
                    add_clipboard,
                    dropped,
                    clear_request,
                    can_clear,
                    restore,
                    lang: lang(),
                    on_manage: move |tab: String| {
                        settings_tab.set(tab);
                        settings_open.set(true);
                    },
                }
            }
        }
    }
}
