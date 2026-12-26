//! Settings > General: export the settings and the two link lists to a file, and bring such a file back.

use crate::{
    catalog::{UisBackupError, UisStgBackup, file_name, pack, unpack},
    i18n, links,
    settings::{self, Settings},
};
use dioxus::prelude::*;
use serde_json::{Value, json};
use std::fs;

const APP: &str = env!("CARGO_PKG_NAME");
/// What was there before the last import, in the app's own folder. It is an export like any other: it can be imported.
const KEPT: &str = "before-import.json";

#[derive(Clone)]
struct Incoming {
    settings: Settings,
    /// `None` = the file holds no lists: the ones there are stay.
    links: Option<Vec<links::Saved>>,
}

/// What the field says after an export or an import.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Said {
    Imported,
    OtherApp,
    BadFile,
    Failed,
}

/// The text of an export of what is there now.
fn export_text(current: &Settings) -> Option<String> {
    let data = json!({ "settings": serde_json::to_value(current).ok()?, "links": serde_json::to_value(links::load()).ok()? });
    Some(pack(APP, env!("CARGO_PKG_VERSION"), data))
}

/// What an export brings, or why it is refused.
fn incoming(text: &str) -> Result<Incoming, Said> {
    let data = unpack(APP, text).map_err(|e| match e {
        UisBackupError::OtherApp => Said::OtherApp,
        UisBackupError::NotABackup => Said::BadFile,
    })?;
    let settings = data.get("settings").and_then(|s| settings::from_text(&s.to_string())).ok_or(Said::BadFile)?;
    let links = match data.get("links") {
        None | Some(Value::Null) => None,
        Some(rows) => Some(links::usable(serde_json::from_value(rows.clone()).map_err(|_| Said::BadFile)?)),
    };
    Ok(Incoming { settings, links })
}

#[component]
pub fn BackupSetting(
    settings: Signal<Settings>,
    mut app_lang: Signal<String>,
    mut theme: Signal<String>,
    mut restore: Signal<Option<Vec<links::Saved>>>,
    /// Downloads are running or waiting: an import would take their rows away.
    busy: bool,
) -> Element {
    let mut pending = use_signal(|| Option::<Incoming>::None);
    // The words are looked up at each render: an import may change the language.
    let mut said = use_signal(|| Option::<Said>::None);
    // The language and the theme live in their own signals: the settings signal does not hold what they are now.
    let current = move || {
        let mut all = settings.peek().clone();
        all.lang = app_lang.peek().clone();
        all.theme = theme.peek().clone();
        all
    };
    let code = app_lang();
    let t = |key: &str| i18n::t(&code, key);
    let (message, failed) = match said() {
        None => (String::new(), false),
        Some(now) => (
            match now {
                Said::Imported => t("msgStgBackupImported"),
                Said::OtherApp => t("msgStgBackupOtherApp"),
                Said::BadFile => t("msgStgBackupBadFile"),
                Said::Failed => t("msgStgBackupFailed"),
            },
            now != Said::Imported,
        ),
    };

    rsx! {
        UisStgBackup {
            label: t("lblStgBackup"),
            hint: t("msgStgBackupHint"),
            btn_export: t("btnStgBackupExport"),
            btn_import: t("btnStgBackupImport"),
            message,
            failed,
            disabled: busy,
            asking: pending.read().is_some() && !busy,
            ask_title: t("ttlStgBackupAsk"),
            ask_text: t("msgStgBackupAsk"),
            btn_cancel: t("btnStgBackupCancel"),
            btn_replace: t("btnStgBackupReplace"),
            on_export: move |_| {
                let window = dioxus::desktop::window();
                spawn(async move {
                    said.set(None);
                    let picked = rfd::AsyncFileDialog::new().set_parent(&window.window).set_file_name(file_name(crate::APP_NAME).await).add_filter("JSON", &["json"]).save_file().await;
                    let Some(file) = picked else { return };
                    let written = export_text(&current()).is_some_and(|text| fs::write(file.path(), text).is_ok());
                    if !written {
                        said.set(Some(Said::Failed));
                    }
                });
            },
            on_import: move |_| {
                let window = dioxus::desktop::window();
                spawn(async move {
                    said.set(None);
                    let Some(file) = rfd::AsyncFileDialog::new().set_parent(&window.window).add_filter("JSON", &["json"]).pick_file().await else { return };
                    match fs::read_to_string(file.path()).map_err(|_| Said::BadFile).and_then(|text| incoming(&text)) {
                        Ok(new) => pending.set(Some(new)),
                        Err(why) => said.set(Some(why)),
                    }
                });
            },
            on_replace: move |_| {
                let Some(new) = pending.write().take() else { return };
                // No copy of what is there, no import.
                let kept = settings::app_dir().zip(export_text(&current())).is_some_and(|(dir, text)| fs::create_dir_all(&dir).is_ok() && fs::write(dir.join(KEPT), text).is_ok());
                if !kept {
                    said.set(Some(Said::Failed));
                    return;
                }
                app_lang.set(new.settings.lang.clone());
                theme.set(new.settings.theme.clone());
                settings.set(new.settings);
                if let Some(rows) = new.links {
                    restore.set(Some(rows));
                }
                said.set(Some(Said::Imported));
            },
            on_cancel: move |_| pending.set(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_brings_back_the_settings_and_the_lists() {
        let current = Settings { theme: "dark".to_owned(), ..Settings::default() };
        let data = json!({ "settings": serde_json::to_value(&current).unwrap(), "links": [{ "url": "https://example.test/a", "audio": true }, { "url": "" }] });
        let back = incoming(&pack(APP, "1.0.0", data)).unwrap();
        assert!(back.settings == current);
        assert_eq!(back.links.unwrap().len(), 1);
    }

    #[test]
    fn a_file_that_holds_no_settings_is_refused_and_one_without_lists_keeps_them() {
        for data in [json!({}), json!({ "settings": 3 }), json!({ "settings": { "replace": "yes" } }), json!({ "settings": {}, "links": 4 })] {
            assert_eq!(incoming(&pack(APP, "1.0.0", data)).err(), Some(Said::BadFile));
        }
        assert_eq!(incoming(&pack("another", "1.0.0", json!({}))).err(), Some(Said::OtherApp));
        assert!(incoming(&pack(APP, "1.0.0", json!({ "settings": {} }))).unwrap().links.is_none());
    }
}
