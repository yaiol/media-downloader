//! The preset editor, a page of the Settings view: the list on the left (drag a row to reorder, new, duplicate, delete), the options of
//! the selected preset on the right. Every change is stored at once, there is no Save button. The saved order is the order of the
//! panel's drop-down too.
//!
//! ⚠ NO HARDCODED UI STRINGS. File types (MP4, MKV, WebM, MP3, M4A, Opus) and heights (1080p) are names and stay literal;
//! everything else goes through the t() lookup with a literal key at the call site.

use crate::catalog::{UisLvwEditor, UisLvwRow, uis_lvw_move};
use crate::{
    catalog::UisNum,
    i18n,
    settings::{self, Settings},
};
use dioxus::prelude::*;
use dioxus_free_icons::{
    Icon,
    icons::ld_icons::{LdFolderOpen},
};
use engine::{
    destination::{self, Destination, Kind},
    preset::{self, AudioFormat, Container, Mode, Preset},
    bandwidth::{self, Bandwidth},
};

/// The keys of the Settings tabs of the video presets and of the audio presets (as in Video Studio).
pub const PRESETS: &str = "presets";
pub const AUDIO: &str = "audio";
/// The key of the Settings tab of the destinations.
pub const DESTINATIONS: &str = "destinations";
/// The Tags tab: what is written into a downloaded file.
pub const TAGS: &str = "tags";

fn edit_preset(mut settings: Signal<Settings>, audio: bool, id: &str, edit: impl FnOnce(&mut Preset)) {
    let mut s = settings.write();
    if let Some(p) = s.list_mut(audio).iter_mut().find(|p| p.id == id) {
        edit(p);
    }
}

#[component]
pub fn PresetEditor(settings: Signal<Settings>, audio: bool) -> Element {
    let mut selected = use_signal(|| settings.read().picked_id(audio).to_owned());

    let lang = settings.read().lang.clone();
    let t = |key: &str| i18n::t(&lang, key);

    let presets = engine::preset::repaired(settings.read().list(audio).clone(), audio);
    let current = presets.iter().find(|p| p.id == selected()).unwrap_or(&presets[0]).clone();
    let cur_id = current.id.clone();
    let can_delete = presets.len() > 1;

    let s_new = t("btnMngNew");
    let s_dup = t("btnMngDuplicate");
    let s_del = t("btnMngDelete");
    let s_reorder = t("msgMngReorderHint");
    let s_name = t("lblPrsName");
    let s_height = t("lblPrsMaxHeight");
    let s_best = t("lblPrsHeightBest");
    let s_container = t("lblPrsContainer");
    let s_format = t("lblPrsAudioFormat");
    let s_format_best = t("lblPrsFormatBest");

    let id_for_name = cur_id.clone();
    let id_for_height = cur_id.clone();
    let id_for_container = cur_id.clone();
    let id_for_format = cur_id.clone();
    let id_for_dup = cur_id.clone();
    let id_for_del = cur_id.clone();

    // The heights offered, plus the one this preset already holds when it is not among them (a file edited by hand).
    let (max_height, container, format) = match &current.mode {
        Mode::Video { max_height, container } => (*max_height, Some(*container), None),
        Mode::Audio { format } => (None, None, Some(*format)),
    };
    let mut heights: Vec<u32> = preset::HEIGHTS.to_vec();
    if let Some(h) = max_height {
        if !heights.contains(&h) {
            heights.push(h);
            heights.sort_unstable_by(|a, b| b.cmp(a));
        }
    }

    rsx! {
        UisLvwEditor {
            items: presets.iter().map(|p| UisLvwRow { key: p.id.clone(), name: p.name.clone(), sub: None, badge: Some(p.badge().to_string()), fixed: false }).collect::<Vec<_>>(),
            selected: cur_id.clone(),
            new_label: s_new.clone(),
            duplicate_label: s_dup,
            delete_label: s_del,
            hint: s_reorder,
            can_delete,
            on_select: move |id: String| {
                selected.set(id.clone());
                settings.write().set_picked(audio, id.clone());
            },
            on_move: move |(from, over): (String, String)| uis_lvw_move(settings.write().list_mut(audio), |p| p.id.as_str(), &from, &over),
            on_new: move |_| {
                let p = Preset::new(&s_new, audio);
                selected.set(p.id.clone());
                settings.write().list_mut(audio).push(p);
            },
            on_duplicate: move |_| {
                let src = settings.read().list(audio).iter().find(|p| p.id == id_for_dup).cloned();
                if let Some(mut p) = src {
                    p.id = preset::new_id();
                    p.name = format!("{} 2", p.name);
                    selected.set(p.id.clone());
                    settings.write().list_mut(audio).push(p);
                }
            },
            on_delete: move |_| {
                settings.write().list_mut(audio).retain(|p| p.id != id_for_del);
                let first = engine::preset::repaired(settings.read().list(audio).clone(), audio)[0].id.clone();
                selected.set(first.clone());
                // The one picked in the panel may be the one just deleted.
                if !settings.read().list(audio).iter().any(|p| p.id == settings.read().picked_id(audio)) {
                    settings.write().set_picked(audio, first);
                }
            },
            div { class: "uis-lvw-edit-form",
                div { class: "uis-fld-labelled",
                    label { class: "uis-fld-labelled-label", "{s_name}" }
                    input {
                        class: "uis-txt",
                        value: "{current.name}",
                        oninput: move |e| {
                            let v = e.value();
                            edit_preset(settings, audio, &id_for_name, |p| p.name = v);
                        },
                    }
                }
                if let Some(container) = container {
                    div { class: "uis-fld-labelled",
                        label { class: "uis-fld-labelled-label", "{s_height}" }
                        select {
                            class: "uis-ddn-std",
                            value: "{max_height.map(|h| h.to_string()).unwrap_or_default()}",
                            onchange: move |e| {
                                let h = e.value().parse::<u32>().ok();
                                edit_preset(settings, audio, &id_for_height, |p| {
                                    if let Mode::Video { max_height, .. } = &mut p.mode {
                                        *max_height = h;
                                    }
                                });
                            },
                            option { value: "", selected: max_height.is_none(), "{s_best}" }
                            for h in heights.iter().copied() {
                                option { key: "{h}", value: "{h}", selected: max_height == Some(h), "{h}p" }
                            }
                        }
                    }
                    div { class: "uis-fld-labelled",
                        label { class: "uis-fld-labelled-label", "{s_container}" }
                        select {
                            class: "uis-ddn-std",
                            value: "{container.id()}",
                            onchange: move |e| {
                                if let Some(c) = Container::from_id(&e.value()) {
                                    edit_preset(settings, audio, &id_for_container, |p| {
                                        if let Mode::Video { container, .. } = &mut p.mode {
                                            *container = c;
                                        }
                                    });
                                }
                            },
                            for c in Container::ALL {
                                option { key: "{c.id()}", value: "{c.id()}", selected: c == container,
                                    if c == Container::Best { "{s_format_best}" } else { "{c.label()}" }
                                }
                            }
                        }
                    }
                }
                if let Some(format) = format {
                    div { class: "uis-fld-labelled",
                        label { class: "uis-fld-labelled-label", "{s_format}" }
                        select {
                            class: "uis-ddn-std",
                            value: "{format.id()}",
                            onchange: move |e| {
                                if let Some(f) = AudioFormat::from_id(&e.value()) {
                                    edit_preset(settings, audio, &id_for_format, |p| p.mode = Mode::Audio { format: f });
                                }
                            },
                            for f in AudioFormat::ALL {
                                option { key: "{f.id()}", value: "{f.id()}", selected: f == format,
                                    if f == AudioFormat::Best { "{s_format_best}" } else { "{f.label()}" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn edit_destination(mut settings: Signal<Settings>, id: &str, edit: impl FnOnce(&mut Destination)) {
    let mut s = settings.write();
    if let Some(d) = s.destinations.iter_mut().find(|d| d.id == id) {
        edit(d);
    }
}

/// Which of a destination's two patterns a box holds.
#[derive(Clone, Copy, PartialEq)]
enum Pattern {
    File,
    Set,
}

/// The id of a pattern's text box, so a click on a name can ask the box where its caret is.
fn pattern_box_id(which: Pattern, id: &str) -> String {
    match which {
        Pattern::File => format!("dst-file-{id}"),
        Pattern::Set => format!("dst-set-{id}"),
    }
}

/// A click on a name puts it in the pattern AT THE CARET (over the selection, when there is one), not at the end:
/// the box is asked where its caret is (a box keeps it while the button has the focus), the name is spliced in, and the
/// caret goes back after it, in the box.
fn add_token(settings: Signal<Settings>, which: Pattern, id: String, token: &'static str) {
    spawn(async move {
        let box_id = pattern_box_id(which, &id);
        let mut ev = document::eval(&format!(
            "const b = document.getElementById('{box_id}'); dioxus.send(b ? [b.selectionStart, b.selectionEnd] : [-1, -1]);"
        ));
        let (from, to) = match ev.recv::<[i64; 2]>().await {
            Ok([a, b]) if a >= 0 && b >= 0 => (a as usize, b as usize),
            _ => (usize::MAX, usize::MAX),
        };
        let current = settings.read().destinations.iter().find(|d| d.id == id).map(|d| match which {
            Pattern::File => d.pattern.clone(),
            Pattern::Set => d.set_pattern.clone(),
        });
        let Some(text) = current else { return };
        let (next, caret) = with_token(&text, from, to, token);
        edit_destination(settings, &id, |d| match which {
            Pattern::File => d.pattern = next,
            Pattern::Set => d.set_pattern = next,
        });
        // After the page has taken the new text: back into the box, the caret after the name just placed.
        let _ = document::eval(&format!(
            "setTimeout(() => {{ const b = document.getElementById('{box_id}'); if (b) {{ b.focus(); b.setSelectionRange({caret}, {caret}); }} }}, 30);"
        ));
    });
}

/// `text` with `{token}` put over the span from..to (positions in UTF-16 units, as a box reports them; either one past
/// the end, or `usize::MAX`, = the end), and the caret position (UTF-16 units) just after the name.
fn with_token(text: &str, from: usize, to: usize, token: &str) -> (String, usize) {
    let byte = |pos: usize| {
        let mut units = 0usize;
        for (i, ch) in text.char_indices() {
            if units >= pos {
                return i;
            }
            units += ch.len_utf16();
        }
        text.len()
    };
    let (a, b) = (byte(from.min(to)), byte(from.max(to)));
    let name = format!("{{{token}}}");
    let caret = text[..a].encode_utf16().count() + name.encode_utf16().count();
    (format!("{}{}{}", &text[..a], name, &text[b..]), caret)
}

/// `audio`: which list the window shows. A destination clicked here becomes the pick of that list.
#[component]
pub fn DestinationEditor(settings: Signal<Settings>, audio: bool) -> Element {
    let mut selected = use_signal(|| settings.read().destination_id_of(audio).to_owned());

    let lang = settings.read().lang.clone();
    let t = |key: &str| i18n::t(&lang, key);

    let dests = settings.read().destinations.clone();
    let current = dests.iter().find(|d| d.id == selected()).unwrap_or(&dests[0]).clone();
    let cur_id = current.id.clone();
    // A destination can go only when the others still offer one for each list.
    let can_delete = [false, true].into_iter().all(|audio| dests.iter().any(|d| d.id != current.id && d.kind.serves(audio)));
    let (s_video, s_audio) = (t("lblMainVideo"), t("lblWorkAudio"));
    let s_kind = t("lblDstKind");
    let s_kind_both = t("lblDstKindBoth");
    let s_kind_video = t("lblDstKindVideo");
    let s_kind_audio = t("lblDstKindAudio");
    let id_for_kind = cur_id.clone();
    let kind_value = match current.kind {
        Kind::Both => "both",
        Kind::Video => "video",
        Kind::Audio => "audio",
    };

    let s_new = t("btnMngNew");
    let s_dup = t("btnMngDuplicate");
    let s_del = t("btnMngDelete");
    let s_reorder = t("msgMngReorderHint");
    let s_name = t("lblDstName");
    let s_folder = t("lblDstFolder");
    let s_browse = t("btnDstBrowse");
    let s_pattern = t("lblDstFileName");
    let s_hint = if current.kind == Kind::Video { t("msgDstNameHintVideo") } else { t("msgDstNameHint") };
    let s_preview = t("lblDstPreview");
    let s_downloads = t("msgDstDownloadsFolder");

    let id_for_name = cur_id.clone();
    let id_for_folder = cur_id.clone();
    let id_for_browse = cur_id.clone();
    let id_for_pattern = cur_id.clone();
    let id_for_set = cur_id.clone();
    let s_set = t("lblDstSetFolder");
    let s_set_hint = t("msgDstSetFolderHint");
    let id_for_dup = cur_id.clone();
    let id_for_del = cur_id.clone();
    // A set's sub-folder is for sound only: a video destination never has one.
    let sets = current.kind != Kind::Video;
    let example = format!(
        "{}/{}{}",
        settings::folder_of(&current).display(),
        if sets && current.set_folder { format!("{}/", destination::set_preview(&current.set_pattern)) } else { String::new() },
        destination::preview_as(&current.pattern, if current.kind == Kind::Audio { "mp3" } else { "mp4" })
    );
    let id_for_set_pattern = cur_id.clone();
    let s_set_pattern = t("lblDstSetName");
    let s_set_pattern_hint = t("msgDstSetPatternHint");

    rsx! {
        UisLvwEditor {
            items: dests
                .iter()
                .map(|d| {
                    let shown = if d.folder.trim().is_empty() { s_downloads.clone() } else { d.folder.clone() };
                    let badge = match d.kind {
                        Kind::Both => None,
                        Kind::Video => Some(s_video.clone()),
                        Kind::Audio => Some(s_audio.clone()),
                    };
                    UisLvwRow { key: d.id.clone(), name: d.name.clone(), sub: Some(shown), badge, fixed: false }
                })
                .collect::<Vec<_>>(),
            selected: cur_id.clone(),
            new_label: s_new.clone(),
            duplicate_label: s_dup,
            delete_label: s_del,
            hint: s_reorder,
            can_delete,
            on_select: move |id: String| {
                selected.set(id.clone());
                // Only one offered for the list shown becomes its pick.
                if settings.read().destinations.iter().any(|d| d.id == id && d.kind.serves(audio)) {
                    settings.write().set_destination(audio, id.clone());
                }
            },
            on_move: move |(from, over): (String, String)| uis_lvw_move(&mut settings.write().destinations, |d| d.id.as_str(), &from, &over),
            on_new: move |_| {
                let d = Destination::new(&s_new, "");
                selected.set(d.id.clone());
                settings.write().destinations.push(d);
            },
            on_duplicate: move |_| {
                let src = settings.read().destinations.iter().find(|d| d.id == id_for_dup).cloned();
                if let Some(mut d) = src {
                    d.id = preset::new_id();
                    d.name = format!("{} 2", d.name);
                    selected.set(d.id.clone());
                    settings.write().destinations.push(d);
                }
            },
            on_delete: move |_| {
                settings.write().destinations.retain(|d| d.id != id_for_del);
                selected.set(settings.read().destinations[0].id.clone());
                // The one picked in the panel (for either list) may be the one just deleted.
                for kind in [false, true] {
                    let first = settings.read().destinations.iter().find(|d| d.kind.serves(kind)).map(|d| d.id.clone());
                    let gone = !settings.read().destinations.iter().any(|d| d.id == settings.read().destination_id_of(kind));
                    if let (true, Some(first)) = (gone, first)
                        && settings.read().one_off(kind).is_none_or(|one| one.id != settings.read().destination_id_of(kind))
                    {
                        settings.write().set_destination(kind, first);
                    }
                }
            },
            div { class: "uis-lvw-edit-form",
                div { class: "uis-fld-labelled",
                    label { class: "uis-fld-labelled-label", "{s_name}" }
                    input {
                        class: "uis-txt",
                        value: "{current.name}",
                        oninput: move |e| {
                            let v = e.value();
                            edit_destination(settings, &id_for_name, |d| d.name = v);
                        },
                    }
                }
                div { class: "uis-fld-labelled",
                    label { class: "uis-fld-labelled-label", "{s_kind}" }
                    select {
                        class: "uis-ddn-std",
                        value: "{kind_value}",
                        onchange: move |e| {
                            let kind = match e.value().as_str() {
                                "video" => Kind::Video,
                                "audio" => Kind::Audio,
                                _ => Kind::Both,
                            };
                            edit_destination(settings, &id_for_kind, |d| {
                                d.kind = kind;
                                // A video has no sets: its sub-folder choice goes with the kind.
                                if kind == Kind::Video {
                                    d.set_folder = false;
                                }
                            });
                            // The list is kept with one destination for each of the two lists.
                            let fixed = destination::repaired(std::mem::take(&mut settings.write().destinations));
                            settings.write().destinations = fixed;
                        },
                        option { value: "both", selected: kind_value == "both", "{s_kind_both}" }
                        option { value: "video", selected: kind_value == "video", "{s_kind_video}" }
                        option { value: "audio", selected: kind_value == "audio", "{s_kind_audio}" }
                    }
                }
                div { class: "uis-fld-labelled",
                    label { class: "uis-fld-labelled-label", "{s_folder}" }
                    div { class: "uis-lvw-edit-row",
                        input {
                            class: "uis-txt",
                            value: "{current.folder}",
                            placeholder: "{s_downloads}",
                            oninput: move |e| {
                                let v = e.value();
                                edit_destination(settings, &id_for_folder, |d| d.folder = v);
                            },
                        }
                        button {
                            class: "uis-btn",
                            onclick: move |_| {
                                let id = id_for_browse.clone();
                                let window = dioxus::desktop::window();
                                spawn(async move {
                                    if let Some(dir) = rfd::AsyncFileDialog::new().set_parent(&window.window).pick_folder().await {
                                        let v = dir.path().display().to_string();
                                        edit_destination(settings, &id, |d| d.folder = v);
                                    }
                                });
                            },
                            Icon { width: 14, height: 14, icon: LdFolderOpen }
                            "{s_browse}"
                        }
                    }
                }
                div { class: "uis-fld-labelled",
                    label { class: "uis-fld-labelled-label", "{s_pattern}" }
                    input {
                        id: "{pattern_box_id(Pattern::File, &cur_id)}",
                        class: "uis-txt",
                        value: "{current.pattern}",
                        oninput: move |e| {
                            let v = e.value();
                            edit_destination(settings, &id_for_pattern, |d| d.pattern = v);
                        },
                    }
                    div { class: "uis-lvw-edit-tokens",
                        for token in current.kind.tokens() {
                            {
                                let id = cur_id.clone();
                                rsx! {
                                    button {
                                        key: "{token}",
                                        class: "uis-chp",
                                        onclick: move |_| add_token(settings, Pattern::File, id.clone(), token),
                                        "{token}"
                                    }
                                }
                            }
                        }
                    }
                    p { class: "uis-hnt", "{s_hint}" }
                }
                if sets {
                div { class: "uis-fld-labelled",
                    label { class: "uis-chk-lbl",
                        input {
                            r#type: "checkbox",
                            class: "uis-chk-box",
                            checked: current.set_folder,
                            onchange: move |e| {
                                let on = e.checked();
                                edit_destination(settings, &id_for_set, |d| d.set_folder = on);
                            },
                        }
                        "{s_set}"
                    }
                    p { class: "uis-hnt", "{s_set_hint}" }
                }
                }
                if sets && current.set_folder {
                    div { class: "uis-fld-labelled",
                        label { class: "uis-fld-labelled-label", "{s_set_pattern}" }
                        input {
                            id: "{pattern_box_id(Pattern::Set, &cur_id)}",
                            class: "uis-txt",
                            value: "{current.set_pattern}",
                            oninput: move |e| {
                                let v = e.value();
                                edit_destination(settings, &id_for_set_pattern, |d| d.set_pattern = v);
                            },
                        }
                        div { class: "uis-lvw-edit-tokens",
                            for token in destination::SET_TOKENS {
                                {
                                    let id = cur_id.clone();
                                    rsx! {
                                        button {
                                            key: "{token}",
                                            class: "uis-chp",
                                            onclick: move |_| add_token(settings, Pattern::Set, id.clone(), token),
                                            "{token}"
                                        }
                                    }
                                }
                            }
                        }
                        p { class: "uis-hnt", "{s_set_pattern_hint}" }
                    }
                }
                div { class: "uis-fld-labelled",
                    label { class: "uis-fld-labelled-label", "{s_preview}" }
                    div { class: "uis-lvw-edit-example", "{example}" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::with_token;

    #[test]
    fn a_name_goes_in_at_the_caret_not_at_the_end() {
        assert_eq!(with_token("{title}", 0, 0, "track"), ("{track}{title}".to_owned(), 7));
        assert_eq!(with_token("{track}-{title}", 7, 7, "id"), ("{track}{id}-{title}".to_owned(), 11));
        assert_eq!(with_token("{track}-{title}", 15, 15, "id"), ("{track}-{title}{id}".to_owned(), 19));
    }

    #[test]
    fn a_selection_is_replaced_and_a_caret_past_the_end_means_the_end() {
        assert_eq!(with_token("{track}-{title}", 7, 8, "id"), ("{track}{id}{title}".to_owned(), 11));
        assert_eq!(with_token("{title}", 4, 2, "id"), ("{t{id}le}".to_owned(), 6));
        assert_eq!(with_token("{title}", usize::MAX, usize::MAX, "id"), ("{title}{id}".to_owned(), 11));
        assert_eq!(with_token("", 0, 0, "id"), ("{id}".to_owned(), 4));
    }

    #[test]
    fn positions_are_utf16_units_as_the_box_reports_them() {
        // "é" is one unit, "𝄞" (outside the BMP) is two: a caret after both is at 3.
        assert_eq!(with_token("é𝄞x", 3, 3, "id"), ("é𝄞{id}x".to_owned(), 7));
    }
}

/// The key of the Settings tab of the bandwidth sets.
pub const BANDWIDTH: &str = "bandwidth";

/// The limit a set gets when "Unlimited" is unticked: a number to start from, in KB per second.
const FIRST_LIMIT_KBPS: u32 = 500;

fn edit_bandwidth(mut settings: Signal<Settings>, id: &str, edit: impl FnOnce(&mut Bandwidth)) {
    let mut s = settings.write();
    if let Some(t) = s.bandwidths.iter_mut().find(|t| t.id == id) {
        edit(t);
    }
}

/// What a set says under its name in the list: its limit and how many download at once.
fn bandwidth_summary(set: &Bandwidth, unlimited: &str, at_once: &str) -> String {
    let limit = match set.limit_kbps {
        Some(k) => format!("{k} KB/s"),
        None => unlimited.to_owned(),
    };
    format!("{limit} · {}", at_once.replace("{n}", &set.parallel.to_string()))
}

/// Settings > Network: the sets the footer's Bandwidth drop-down offers, each a limit for all the downloads together and a count of
/// downloads at once. A list kept like the destinations: new, duplicate, delete, drag to reorder; a click picks the set in the footer too.
#[component]
pub fn BandwidthEditor(settings: Signal<Settings>) -> Element {
    let mut selected = use_signal(|| settings.read().bandwidth_id.clone());

    let lang = settings.read().lang.clone();
    let t = |key: &str| i18n::t(&lang, key);

    let sets = settings.read().bandwidths.clone();
    let current = sets.iter().find(|x| x.id == selected()).unwrap_or(&sets[0]).clone();
    let cur_id = current.id.clone();
    let can_delete = sets.len() > 1;
    let unlimited = current.limit_kbps.is_none();

    let s_new = t("btnMngNew");
    let s_dup = t("btnMngDuplicate");
    let s_del = t("btnMngDelete");
    let s_reorder = t("msgMngReorderHint");
    let s_name = t("lblBwName");
    let s_limit = t("lblBwLimit");
    let s_unlimited = t("lblBwUnlimited");
    let s_limit_hint = t("msgBwLimitHint");
    let s_parallel = t("lblBwParallel");
    let s_at_once = t("msgBwAtOnce");

    let id_for_name = cur_id.clone();
    let id_for_unlimited = cur_id.clone();
    let id_for_limit = cur_id.clone();
    let id_for_parallel = cur_id.clone();
    let id_for_dup = cur_id.clone();
    let id_for_del = cur_id.clone();

    rsx! {
        UisLvwEditor {
            items: sets
                .iter()
                .map(|set| {
                    let summary = bandwidth_summary(set, &s_unlimited, &s_at_once);
                    UisLvwRow { key: set.id.clone(), name: set.name.clone(), sub: Some(summary), badge: None, fixed: false }
                })
                .collect::<Vec<_>>(),
            selected: cur_id.clone(),
            new_label: s_new.clone(),
            duplicate_label: s_dup,
            delete_label: s_del,
            hint: s_reorder,
            can_delete,
            on_select: move |id: String| {
                selected.set(id.clone());
                settings.write().bandwidth_id = id.clone();
            },
            on_move: move |(from, over): (String, String)| uis_lvw_move(&mut settings.write().bandwidths, |x| x.id.as_str(), &from, &over),
            on_new: move |_| {
                let set = Bandwidth::new(&s_new);
                selected.set(set.id.clone());
                settings.write().bandwidths.push(set);
            },
            on_duplicate: move |_| {
                let src = settings.read().bandwidths.iter().find(|x| x.id == id_for_dup).cloned();
                if let Some(mut set) = src {
                    set.id = preset::new_id();
                    set.name = format!("{} 2", set.name);
                    selected.set(set.id.clone());
                    settings.write().bandwidths.push(set);
                }
            },
            on_delete: move |_| {
                settings.write().bandwidths.retain(|x| x.id != id_for_del);
                let first = settings.read().bandwidths[0].id.clone();
                selected.set(first.clone());
                // The one picked in the panel may be the one just deleted.
                if !settings.read().bandwidths.iter().any(|x| x.id == settings.read().bandwidth_id) {
                    settings.write().bandwidth_id = first;
                }
            },
            div { class: "uis-lvw-edit-form",
                div { class: "uis-fld-labelled",
                    label { class: "uis-fld-labelled-label", "{s_name}" }
                    input {
                        class: "uis-txt",
                        value: "{current.name}",
                        oninput: move |e| {
                            let v = e.value();
                            edit_bandwidth(settings, &id_for_name, |x| x.name = v);
                        },
                    }
                }
                div { class: "uis-fld-labelled",
                    label { class: "uis-fld-labelled-label", "{s_limit}" }
                    div { class: "uis-lvw-edit-row",
                        label { class: "uis-chk-lbl",
                            input {
                                r#type: "checkbox",
                                class: "uis-chk-box",
                                checked: unlimited,
                                onchange: move |e| {
                                    let on = e.checked();
                                    edit_bandwidth(settings, &id_for_unlimited, |x| x.limit_kbps = if on { None } else { Some(FIRST_LIMIT_KBPS) });
                                },
                            }
                            "{s_unlimited}"
                        }
                        UisNum {
                            value: current.limit_kbps.map(f64::from),
                            min: Some(1.0),
                            max: Some(1_000_000.0),
                            step: 50.0,
                            decimals: Some(0),
                            width: "96px".to_owned(),
                            disabled: unlimited,
                            on_change: move |v: Option<f64>| {
                                if let Some(v) = v {
                                    edit_bandwidth(settings, &id_for_limit, |x| x.limit_kbps = Some(v.round().max(1.0) as u32));
                                }
                            },
                        }
                        span { "KB/s" }
                    }
                    p { class: "uis-hnt", "{s_limit_hint}" }
                }
                div { class: "uis-fld-labelled",
                    label { class: "uis-fld-labelled-label", "{s_parallel}" }
                    select {
                        class: "uis-ddn-std",
                        value: "{current.parallel}",
                        onchange: move |e| {
                            if let Ok(n) = e.value().parse::<u32>() {
                                edit_bandwidth(settings, &id_for_parallel, |x| x.parallel = n.clamp(1, bandwidth::MAX_PARALLEL));
                            }
                        },
                        for n in 1..=bandwidth::MAX_PARALLEL {
                            option { key: "{n}", value: "{n}", selected: n == current.parallel, "{n}" }
                        }
                    }
                }
            }
        }
    }
}
