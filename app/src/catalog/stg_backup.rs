// twin: uis-stg-backup.jsx jsx@54c71d8e2ad9 rsx@bc197fd1f803
//! UisStgBackup — twin of `uis-stg-backup.jsx`: the "Backup" field of the settings page (Export / Import), the
//! question asked before an import replaces what is there, and the file format both read and write.
//!
//! The file is JSON: `{ "app": <id>, "version": <app version>, "format": 1, "data": { … } }`. What `data` holds is the
//! app's: `pack` wraps it, `unpack` hands it back and refuses a file of another app. The control picks no file and
//! writes none - the app does, then tells it what to show.
//!
//! Differs: none.

use dioxus::prelude::*;
use dioxus_free_icons::{
    Icon,
    icons::ld_icons::{LdDownload, LdUpload, LdX},
};
use serde_json::{Value, json};

const FORMAT: u64 = 1;

/// Why a file is not imported.
#[derive(Debug, PartialEq)]
pub enum UisBackupError {
    /// Not an export at all, or one of a later format than this build reads.
    NotABackup,
    /// An export of another app.
    OtherApp,
}

/// The text of an export of `app`.
pub fn pack(app: &str, version: &str, data: Value) -> String {
    serde_json::to_string_pretty(&json!({ "app": app, "version": version, "format": FORMAT, "data": data })).unwrap_or_default()
}

/// The `data` of an export of `app`.
pub fn unpack(app: &str, text: &str) -> Result<Value, UisBackupError> {
    let mut file: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|_| UisBackupError::NotABackup)?;
    let from = file.get("app").and_then(Value::as_str).ok_or(UisBackupError::NotABackup)?;
    if from != app {
        return Err(UisBackupError::OtherApp);
    }
    if file.get("format").and_then(Value::as_u64) != Some(FORMAT) {
        return Err(UisBackupError::NotABackup);
    }
    match file.get_mut("data").map(Value::take) {
        Some(data) if data.is_object() => Ok(data),
        _ => Err(UisBackupError::NotABackup),
    }
}

/// The name proposed for an export: the app's name and today's date, `Name 20261225.json`. The date is the page's: the
/// machine's local day.
pub async fn file_name(app_name: &str) -> String {
    let today = document::eval("const d = new Date(); return d.getFullYear() * 10000 + (d.getMonth() + 1) * 100 + d.getDate();").join::<u32>().await;
    match today {
        Ok(day) => format!("{app_name} {day}.json"),
        Err(_) => format!("{app_name}.json"),
    }
}

#[component]
pub fn UisStgBackup(
    label: String,
    hint: String,
    btn_export: String,
    btn_import: String,
    /// What happened last, already translated; empty = nothing to say.
    #[props(default)]
    message: String,
    /// The message reports a failure.
    #[props(default)]
    failed: bool,
    /// Both buttons off (the app is busy with something an import would break).
    #[props(default)]
    disabled: bool,
    /// A file is picked and readable: ask before replacing.
    #[props(default)]
    asking: bool,
    ask_title: String,
    ask_text: String,
    btn_cancel: String,
    btn_replace: String,
    on_export: EventHandler<()>,
    on_import: EventHandler<()>,
    on_replace: EventHandler<()>,
    on_cancel: EventHandler<()>,
) -> Element {
    rsx! {
        document::Style { {include_str!("../../assets/uis-fld-labelled.css")} }
        div { class: "uis-fld-labelled ruled",
            label { class: "uis-fld-labelled-label", "{label}" }
            div { class: "uis-cmp-row",
                button { r#type: "button", class: "uis-btn", disabled, onclick: move |_| on_export.call(()),
                    Icon { width: 14, height: 14, icon: LdUpload }
                    "{btn_export}"
                }
                button { r#type: "button", class: "uis-btn", disabled, onclick: move |_| on_import.call(()),
                    Icon { width: 14, height: 14, icon: LdDownload }
                    "{btn_import}"
                }
            }
            p { class: "uis-hnt", "{hint}" }
            if !message.is_empty() {
                p { class: if failed { "uis-hnt warn" } else { "uis-hnt" }, role: "status", "{message}" }
            }
        }
        if asking {
            div { class: "uis-dl-backdrop", onmousedown: move |_| on_cancel.call(()),
                onkeydown: move |e| {
                    if e.key() == Key::Escape {
                        e.stop_propagation();
                        on_cancel.call(());
                    }
                },
                div { class: "uis-dlg", onmousedown: move |e| e.stop_propagation(),
                    div { class: "uis-dlg-head",
                        span { class: "uis-dlg-title", "{ask_title}" }
                        button { r#type: "button", class: "uis-dl-close", title: "{btn_cancel}", "aria-label": "{btn_cancel}", onclick: move |_| on_cancel.call(()),
                            Icon { width: 16, height: 16, icon: LdX }
                        }
                    }
                    div { class: "uis-dlg-body", "{ask_text}" }
                    div { class: "uis-dlg-foot",
                        span { class: "uis-bar-spacer" }
                        button { r#type: "button", class: "uis-btn subtle",
                            onmounted: move |e| async move {
                                let _ = e.set_focus(true).await;
                            },
                            onclick: move |_| on_cancel.call(()),
                            "{btn_cancel}"
                        }
                        button { r#type: "button", class: "uis-btn primary", onclick: move |_| on_replace.call(()), "{btn_replace}" }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_comes_back_as_it_was_packed() {
        let data = json!({ "settings": { "theme": "dark" } });
        assert_eq!(unpack("one", &pack("one", "1.0.0", data.clone())), Ok(data));
    }

    #[test]
    fn another_apps_file_and_anything_else_are_refused() {
        assert_eq!(unpack("two", &pack("one", "1.0.0", json!({}))), Err(UisBackupError::OtherApp));
        for text in ["", "{ not json", "{}", r#"{ "theme": "dark" }"#, r#"{ "app": "one", "format": 2, "data": {} }"#, r#"{ "app": "one", "format": 1, "data": 3 }"#] {
            assert_eq!(unpack("one", text), Err(UisBackupError::NotABackup), "{text}");
        }
    }
}
