//! "Hotkeys" page: the workflows (key → capture → tasks), synced into niri on every change.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib};
use niriscreen::config::{BuiltinTask, CaptureKind, Task, Workflow};
use niriscreen::{tr, trf};

use crate::CtxRef;

pub fn page(ctx: &CtxRef) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::new();
    let group = adw::PreferencesGroup::builder()
        .title(tr!("Сценарии", "Workflows"))
        .description(tr!(
            "Сценарий: сочетание клавиш → что снимать → что сделать со снимком. Сочетания сразу записываются в настройки niri.",
            "Key → what to capture → what to do with it. Keys are written to the niri config right away."
        ))
        .build();
    let add = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text(tr!("Добавить сценарий", "Add workflow"))
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    group.set_header_suffix(Some(&add));
    page.add(&group);

    let niri_group = adw::PreferencesGroup::builder().title("niri").build();
    let take_over = adw::SwitchRow::builder()
        .title(tr!("Перехватывать сочетания, занятые в niri", "Take over keys niri already uses"))
        .subtitle(tr!(
            "Например, Print из стандартного конфига niri. Его собственные привязки не меняются: наши подключаются позже и важнее.",
            "For example Print in niri's stock config. Its own binds stay as they are: ours are loaded later and win."
        ))
        .active(ctx.cfg.borrow().niri.override_conflicts)
        .build();
    let c = ctx.clone();
    take_over.connect_active_notify(move |sw| {
        let on = sw.is_active();
        c.edit(|cfg| cfg.niri.override_conflicts = on);
        c.sync_binds();
    });
    niri_group.add(&take_over);
    page.add(&niri_group);

    // The list is rebuilt after add/delete (indices shift). Rows reach the rebuild
    // function through a slot, since it creates them itself.
    let rows: Rc<RefCell<Vec<adw::ExpanderRow>>> = Rc::default();
    let slot: Refill = Rc::default();
    let refill: Rc<dyn Fn()> = {
        let (ctx, group, rows, slot) = (ctx.clone(), group.clone(), rows.clone(), slot.clone());
        Rc::new(move || {
            for r in rows.borrow_mut().drain(..) {
                group.remove(&r);
            }
            let n = ctx.cfg.borrow().workflows.len();
            for i in 0..n {
                let row = workflow_row(&ctx, i, &slot);
                group.add(&row);
                rows.borrow_mut().push(row);
            }
        })
    };
    slot.replace(Some(refill.clone()));
    refill();

    let c = ctx.clone();
    add.connect_clicked(move |_| {
        c.edit(|cfg| {
            let mut n = cfg.workflows.len() + 1;
            while cfg.workflows.iter().any(|w| w.name == format!("workflow-{n}")) {
                n += 1;
            }
            cfg.workflows.push(Workflow {
                name: format!("workflow-{n}"),
                key: None,
                capture: CaptureKind::Region,
                tasks: vec![
                    Task::Builtin(BuiltinTask::Save),
                    Task::Builtin(BuiltinTask::Clipboard),
                    Task::Builtin(BuiltinTask::Notify),
                ],
                title: None,
            });
        });
        refill();
    });
    page
}

type Refill = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

fn schedule(slot: &Refill) {
    if let Some(f) = slot.borrow().clone() {
        glib::idle_add_local_once(move || f());
    }
}

fn workflow_row(ctx: &CtxRef, idx: usize, slot: &Refill) -> adw::ExpanderRow {
    let wf = ctx.cfg.borrow().workflows[idx].clone();
    // Subtitle: the ID niri runs (the title already says what is captured).
    let row = adw::ExpanderRow::builder()
        .title(glib::markup_escape_text(&wf.display_title()))
        .subtitle(glib::markup_escape_text(&wf.name))
        .build();

    // Key button on the collapsed row.
    let key_btn = gtk::Button::builder().valign(gtk::Align::Center).build();
    set_key_label(&key_btn, wf.key.as_deref());
    let c = ctx.clone();
    key_btn.connect_clicked(move |btn| record_key(&c, idx, btn));
    row.add_suffix(&key_btn);

    // Title.
    let title = adw::EntryRow::builder()
        .title(tr!("Название (если пусто — по типу снимка)", "Title (empty = from capture kind)"))
        .text(wf.title.clone().unwrap_or_default())
        .show_apply_button(true)
        .build();
    let c = ctx.clone();
    let r = row.clone();
    title.connect_apply(move |e| {
        let t = e.text().trim().to_string();
        c.edit(|cfg| cfg.workflows[idx].title = (!t.is_empty()).then_some(t));
        r.set_title(&glib::markup_escape_text(&c.cfg.borrow().workflows[idx].display_title()));
        c.sync_binds(); // title shows in niri's hotkey overlay
    });
    row.add_row(&title);

    // Internal name (what the niri bind runs).
    let name = adw::EntryRow::builder()
        .title(tr!("Идентификатор (для команды niriscreen run)", "ID for niri: niriscreen run ID"))
        .text(&wf.name)
        .show_apply_button(true)
        .build();
    let c = ctx.clone();
    let r2 = row.clone();
    name.connect_apply(move |e| {
        let n = e.text().trim().to_string();
        let taken = c.cfg.borrow().workflows.iter().enumerate().any(|(i, w)| i != idx && w.name == n);
        if n.is_empty() || taken || n.contains(char::is_whitespace) {
            c.toast(tr!("Идентификатор должен быть непустым, уникальным и без пробелов", "ID must be non-empty, without spaces and unique"));
            e.set_text(&c.cfg.borrow().workflows[idx].name);
            return;
        }
        r2.set_subtitle(&glib::markup_escape_text(&n));
        c.edit(|cfg| cfg.workflows[idx].name = n);
        c.sync_binds();
    });
    row.add_row(&name);

    // Capture kind.
    let labels: Vec<&str> = CaptureKind::ALL.iter().map(|k| k.label()).collect();
    let kind = adw::ComboRow::builder().title(tr!("Что снимать", "Capture")).model(&gtk::StringList::new(&labels)).build();
    kind.set_selected(CaptureKind::ALL.iter().position(|k| *k == wf.capture).unwrap_or(0) as u32);
    let c = ctx.clone();
    let r = row.clone();
    kind.connect_selected_notify(move |k| {
        let kind = CaptureKind::ALL[k.selected() as usize];
        c.edit(|cfg| cfg.workflows[idx].capture = kind);
        r.set_title(&glib::markup_escape_text(&c.cfg.borrow().workflows[idx].display_title()));
    });
    row.add_row(&kind);

    // Built-in tasks.
    let tasks = [
        (BuiltinTask::Save, tr!("Сохранить файл", "Save file")),
        (BuiltinTask::Clipboard, tr!("Картинку в буфер обмена", "Image to clipboard")),
        (BuiltinTask::ClipboardPath, tr!("Путь к файлу в буфер обмена", "File path to clipboard")),
        (BuiltinTask::Notify, tr!("Уведомление", "Notification")),
    ];
    for (task, label) in tasks {
        let sw = adw::SwitchRow::builder().title(label).active(wf.tasks.contains(&Task::Builtin(task))).build();
        let c = ctx.clone();
        sw.connect_active_notify(move |sw| {
            let on = sw.is_active();
            c.edit(|cfg| {
                let t = &mut cfg.workflows[idx].tasks;
                t.retain(|x| *x != Task::Builtin(task));
                if on {
                    // Keep built-ins in a stable order before any commands.
                    let pos = t.iter().position(|x| matches!(x, Task::Command { .. })).unwrap_or(t.len());
                    t.insert(pos, Task::Builtin(task));
                }
            });
        });
        row.add_row(&sw);
    }

    // Command after capture.
    let command = wf
        .tasks
        .iter()
        .find_map(|t| match t {
            Task::Command { command } => Some(command.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let cmd = adw::EntryRow::builder()
        .title(tr!("Команда после снимка ({path} — путь к файлу)", "Command after capture ({path} = file)"))
        .text(&command)
        .show_apply_button(true)
        .build();
    let c = ctx.clone();
    cmd.connect_apply(move |e| {
        let text = e.text().trim().to_string();
        c.edit(|cfg| {
            let t = &mut cfg.workflows[idx].tasks;
            t.retain(|x| !matches!(x, Task::Command { .. }));
            if !text.is_empty() {
                t.push(Task::Command { command: text });
            }
        });
    });
    row.add_row(&cmd);

    // Delete.
    let del = adw::ButtonRow::builder().title(tr!("Удалить сценарий", "Delete workflow")).css_classes(["destructive-action"]).build();
    let c = ctx.clone();
    let slot = slot.clone();
    del.connect_activated(move |_| {
        let name = c.cfg.borrow().workflows.get(idx).map(|w| w.name.clone()).unwrap_or_default();
        c.edit(|cfg| {
            if idx < cfg.workflows.len() {
                cfg.workflows.remove(idx);
            }
        });
        c.sync_binds();
        c.toast(&trf!("Удалено: {}", "Deleted: {}", name));
        schedule(&slot); // after this handler: the row emitting it gets destroyed
    });
    row.add_row(&del);
    row
}

fn set_key_label(btn: &gtk::Button, key: Option<&str>) {
    match key.filter(|k| !k.is_empty()) {
        Some(k) => {
            btn.set_label(&k.split('+').collect::<Vec<_>>().join(" + "));
            btn.add_css_class("monospace");
        }
        None => {
            btn.set_label(tr!("Задать сочетание", "Set key"));
            btn.remove_css_class("monospace");
        }
    }
}

/// Modal "press a key" dialog. niri's own binds are suspended while it is open
/// (keyboard-shortcuts-inhibit), otherwise pressing an already-bound key like Print
/// would trigger niri instead of reaching us.
fn record_key(ctx: &CtxRef, idx: usize, btn: &gtk::Button) {
    let dialog = adw::AlertDialog::new(
        Some(tr!("Нажмите сочетание клавиш", "Press a key combination")),
        Some(tr!("Esc — отмена, Backspace — убрать сочетание", "Esc to cancel, Backspace to remove the key")),
    );
    dialog.add_response("cancel", tr!("Отмена", "Cancel"));
    dialog.set_close_response("cancel");

    let toplevel = ctx.window.surface().and_then(|s| s.downcast::<gdk::Toplevel>().ok());
    if let Some(t) = &toplevel {
        t.inhibit_system_shortcuts(None::<&gdk::Event>);
    }

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let c = ctx.clone();
    let b = btn.clone();
    let d = dialog.clone();
    keys.connect_key_pressed(move |ctl, keyval, keycode, state| {
        if is_modifier(keyval) {
            return glib::Propagation::Proceed;
        }
        let mods = state
            & (gdk::ModifierType::SUPER_MASK
                | gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SHIFT_MASK);
        let plain = mods.is_empty();
        if plain && keyval == gdk::Key::Escape {
            d.close();
            return glib::Propagation::Stop;
        }
        let new_key = if plain && keyval == gdk::Key::BackSpace {
            None
        } else {
            let display = ctl.widget().map(|w| w.display()).unwrap_or_else(|| gdk::Display::default().unwrap());
            Some(combo(&display, keyval, keycode, mods))
        };
        c.edit(|cfg| cfg.workflows[idx].key = new_key.clone());
        set_key_label(&b, new_key.as_deref());
        d.close();
        c.sync_binds();
        glib::Propagation::Stop
    });
    dialog.add_controller(keys);
    dialog.connect_closed(move |_| {
        if let Some(t) = &toplevel {
            t.restore_system_shortcuts();
        }
    });
    dialog.present(Some(&ctx.window));
}

fn is_modifier(k: gdk::Key) -> bool {
    use gdk::Key;
    matches!(
        k,
        Key::Shift_L
            | Key::Shift_R
            | Key::Control_L
            | Key::Control_R
            | Key::Alt_L
            | Key::Alt_R
            | Key::Super_L
            | Key::Super_R
            | Key::Meta_L
            | Key::Meta_R
            | Key::ISO_Level3_Shift
            | Key::ISO_Level5_Shift
            | Key::Hyper_L
            | Key::Hyper_R
            | Key::Caps_Lock
            | Key::Num_Lock
    )
}

/// niri-style combo, independent of the active layout. The key name comes from the
/// unshifted level of the physical key, taken from the first layout where that key is
/// Latin or not a character at all (Print, F8, Space…). So the С/C key records as `C`
/// with a Russian layout active or listed first, and Alt+Print stays `Print` rather
/// than xkb's `Sys_Req`, which is how niri itself matches binds.
fn combo(display: &gdk::Display, keyval: gdk::Key, keycode: u32, mods: gdk::ModifierType) -> String {
    let base_levels: Vec<gdk::Key> = display
        .map_keycode(keycode)
        .map(|v| {
            let mut v: Vec<_> = v.into_iter().filter(|(k, _)| k.level() == 0).collect();
            v.sort_by_key(|(k, _)| k.group());
            v.into_iter().map(|(_, key)| key).collect()
        })
        .unwrap_or_default();
    let latin = |k: &gdk::Key| k.to_unicode().is_none_or(|c| c.is_ascii());
    let base = base_levels.iter().find(|k| latin(k)).or(base_levels.first()).copied().unwrap_or(keyval);
    let mut name = base.name().map(|n| n.to_string()).unwrap_or_default();
    if name.chars().count() == 1 {
        name = name.to_uppercase();
    }
    let mut parts = Vec::new();
    if mods.contains(gdk::ModifierType::SUPER_MASK) {
        parts.push("Mod");
    }
    if mods.contains(gdk::ModifierType::CONTROL_MASK) {
        parts.push("Ctrl");
    }
    if mods.contains(gdk::ModifierType::ALT_MASK) {
        parts.push("Alt");
    }
    if mods.contains(gdk::ModifierType::SHIFT_MASK) {
        parts.push("Shift");
    }
    parts.push(&name);
    parts.join("+")
}
