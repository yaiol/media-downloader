// twin: uis-lvw-editor.jsx jsx@f54bcd2312cd rsx@a2c010c4baf8
//! UisLvwEditor — twin of `uis-lvw-editor.jsx`: a list the user keeps, beside the form that edits the picked
//! entry. On the left New / Duplicate / Delete, the rows (drag one to reorder) and a hint; on the right the
//! caller's form, passed as children. Same classes and element order, so `uis-lvw-editor.css` and the
//! `.uis-lvw*` rules skin it.
//!
//! It owns the shell, the three buttons and the dragging, and nothing about what an entry is: `items` are the
//! rows, `selected` the key shown as active, and the app answers `on_select`, `on_move` (reorder with
//! `uis_lvw_move`), `on_new`, `on_duplicate`, `on_delete`. The form is `div { class: "uis-lvw-edit-form" }`.
//! Differs: none.

use dioxus::{html::input_data::MouseButton, prelude::*};
use dioxus_free_icons::{
    Icon,
    icons::ld_icons::{LdCopy, LdPlus, LdTrash2},
};

/// One row of the list: its key, its name, an optional second line and an optional badge at its end. A `fixed` row
/// (a built-in entry) can be picked but not dragged, and nothing is dragged onto it.
#[derive(Clone, PartialEq)]
pub struct UisLvwRow {
    pub key: String,
    pub name: String,
    pub sub: Option<String>,
    pub badge: Option<String>,
    pub fixed: bool,
}

/// Put the dragged entry into the slot of the one it was dragged over. The saved order IS the order everywhere the
/// list is offered.
pub fn uis_lvw_move<T>(items: &mut Vec<T>, key_of: impl Fn(&T) -> &str, dragged: &str, target: &str) {
    let from = items.iter().position(|x| key_of(x) == dragged);
    let to = items.iter().position(|x| key_of(x) == target);
    if let (Some(from), Some(to)) = (from, to) {
        if from != to {
            let item = items.remove(from);
            items.insert(to, item);
        }
    }
}

#[component]
pub fn UisLvwEditor(
    items: Vec<UisLvwRow>,
    selected: String,
    on_select: EventHandler<String>,
    /// `(dragged key, key it was dragged over)`.
    on_move: EventHandler<(String, String)>,
    on_new: EventHandler<()>,
    on_duplicate: EventHandler<()>,
    on_delete: EventHandler<()>,
    #[props(default = true)] can_duplicate: bool,
    #[props(default = true)] can_delete: bool,
    new_label: String,
    duplicate_label: String,
    delete_label: String,
    hint: String,
    children: Element,
) -> Element {
    let mut dragging = use_signal(|| Option::<String>::None);

    rsx! {
        document::Style { {include_str!("../../assets/uis-listview.css")} }
        document::Style { {include_str!("../../assets/uis-lvw-editor.css")} }
        div { class: "uis-lvw-edit",
            div { class: "uis-lvw-edit-list uis-lvw-reorder",
                div { class: "uis-lvw-edit-actions",
                    button {
                        r#type: "button",
                        class: "uis-btn ico",
                        title: "{new_label}",
                        "aria-label": "{new_label}",
                        onclick: move |_| on_new.call(()),
                        Icon { width: 14, height: 14, icon: LdPlus }
                    }
                    button {
                        r#type: "button",
                        class: "uis-btn ico",
                        title: "{duplicate_label}",
                        "aria-label": "{duplicate_label}",
                        disabled: !can_duplicate,
                        onclick: move |_| on_duplicate.call(()),
                        Icon { width: 14, height: 14, icon: LdCopy }
                    }
                    button {
                        r#type: "button",
                        class: "uis-btn ico",
                        title: "{delete_label}",
                        "aria-label": "{delete_label}",
                        disabled: !can_delete,
                        onclick: move |_| on_delete.call(()),
                        Icon { width: 14, height: 14, icon: LdTrash2 }
                    }
                }
                div { class: "uis-lvw-scroll",
                    for item in items.iter().cloned() {
                        {
                            let active = item.key == selected;
                            let moving = dragging().as_deref() == Some(item.key.as_str());
                            let down = item.key.clone();
                            let over = item.key.clone();
                            let clicked = item.key.clone();
                            let fixed = item.fixed;
                            rsx! {
                                button {
                                    key: "{item.key}",
                                    r#type: "button",
                                    class: match (active, moving) {
                                        (_, true) => "uis-lvw-item reordering",
                                        (true, _) => "uis-lvw-item active",
                                        _ => "uis-lvw-item",
                                    },
                                    onpointerdown: move |e| {
                                        if !fixed && e.trigger_button() == Some(MouseButton::Primary) {
                                            dragging.set(Some(down.clone()));
                                        }
                                    },
                                    onpointerenter: move |e| {
                                        let Some(from) = dragging() else { return };
                                        if !e.held_buttons().contains(MouseButton::Primary) {
                                            dragging.set(None);
                                            return;
                                        }
                                        if !fixed {
                                            on_move.call((from, over.clone()));
                                        }
                                    },
                                    onpointerup: move |_| dragging.set(None),
                                    onclick: move |_| on_select.call(clicked.clone()),
                                    div { class: "uis-lvw-item-body",
                                        div { class: "uis-lvw-item-name", "{item.name}" }
                                        if let Some(sub) = &item.sub {
                                            div { class: "uis-lvw-item-sub", "{sub}" }
                                        }
                                    }
                                    if let Some(badge) = &item.badge {
                                        span { class: "uis-lvw-item-badge", "{badge}" }
                                    }
                                }
                            }
                        }
                    }
                }
                p { class: "uis-hnt", "{hint}" }
            }
            {children}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::uis_lvw_move;

    #[test]
    fn a_dragged_entry_takes_the_slot_it_is_dragged_over() {
        let mut list = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        uis_lvw_move(&mut list, |x| x.as_str(), "a", "c");
        assert_eq!(list, ["b", "c", "a"]);
        uis_lvw_move(&mut list, |x| x.as_str(), "a", "b");
        assert_eq!(list, ["a", "b", "c"]);
        uis_lvw_move(&mut list, |x| x.as_str(), "a", "gone");
        uis_lvw_move(&mut list, |x| x.as_str(), "b", "b");
        assert_eq!(list, ["a", "b", "c"]);
    }
}
