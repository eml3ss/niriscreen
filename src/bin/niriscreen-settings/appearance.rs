//! "Appearance" page: theme.json. Writes go straight to the file, so an open overlay
//! repaints as you click. Colours set here override the base theme (noctalia.json);
//! the reset button removes the override.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, pango};
use niriscreen::theme::{Color, Theme};
use niriscreen::tr;
use serde_json::Value;

use crate::CtxRef;

const BASE: &str = "noctalia.json";

pub fn page(ctx: &CtxRef) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::new();
    let theme = ctx.theme();
    page.add(&palette(ctx));
    page.add(&shapes(ctx, &theme));
    page.add(&magnifier(ctx, &theme));
    page
}

/// Keys present in theme.json itself (overrides), as opposed to inherited ones.
fn own_keys(ctx: &CtxRef) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(&ctx.theme_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn to_rgba(c: Color) -> gdk::RGBA {
    gdk::RGBA::new(c.r as f32 / 255.0, c.g as f32 / 255.0, c.b as f32 / 255.0, c.a as f32 / 255.0)
}

fn from_rgba(c: &gdk::RGBA) -> Color {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color::rgba(q(c.red()), q(c.green()), q(c.blue()), q(c.alpha()))
}

struct ColorRow {
    key: &'static str,
    row: adw::ActionRow,
    button: gtk::ColorDialogButton,
    reset: gtk::Button,
}

fn palette(ctx: &CtxRef) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(tr!("Цвета", "Colours"))
        .description(tr!(
            "Изменения сразу видны на открытом экране выделения.",
            "Changes show up in an open overlay immediately."
        ))
        .build();

    let follow = adw::SwitchRow::builder()
        .title(tr!("Цвета из noctalia", "Colours from noctalia"))
        .subtitle(tr!(
            "Палитра обоев через шаблон noctalia; цвета, заданные ниже, важнее неё",
            "Wallpaper palette via the noctalia template; your colours below override it"
        ))
        .active(own_keys(ctx).get("extends").and_then(Value::as_str) == Some(BASE))
        .build();
    group.add(&follow);

    let specs: [(&'static str, &str); 7] = [
        ("accent", tr!("Акцент", "Accent")),
        ("on_accent", tr!("Текст на акценте", "Text on accent")),
        ("dim", tr!("Затемнение вокруг выделения", "Dimming around the selection")),
        ("surface", tr!("Фон подсказок и лупы", "Hint and magnifier background")),
        ("on_surface", tr!("Текст подсказок", "Hint text")),
        ("window_highlight", tr!("Подсветка окна под курсором", "Highlight of the window under the cursor")),
        ("crosshair", tr!("Перекрестие", "Crosshair")),
    ];
    let busy = Rc::new(Cell::new(false)); // set while we update buttons ourselves
    let mut rows = Vec::new();
    for (key, title) in specs {
        let dialog = gtk::ColorDialog::builder().with_alpha(true).modal(true).build();
        let button = gtk::ColorDialogButton::builder().dialog(&dialog).valign(gtk::Align::Center).build();
        let reset = gtk::Button::builder()
            .icon_name("edit-undo-symbolic")
            .tooltip_text(tr!("Вернуть цвет из палитры", "Back to the palette colour"))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let row = adw::ActionRow::builder().title(title).build();
        row.add_suffix(&reset);
        row.add_suffix(&button);
        row.set_activatable_widget(Some(&button));
        group.add(&row);
        rows.push(ColorRow { key, row, button, reset });
    }
    let rows = Rc::new(rows);

    let refresh = {
        let (ctx, rows, busy) = (ctx.clone(), rows.clone(), busy.clone());
        Rc::new(move || {
            let theme = ctx.theme();
            let own = own_keys(&ctx);
            busy.set(true);
            for r in rows.iter() {
                let c = effective(&theme, r.key);
                r.button.set_rgba(&to_rgba(c));
                let overridden = own.contains_key(r.key);
                r.reset.set_visible(overridden);
                r.row.set_subtitle(&if overridden {
                    format!("{}  ·  {}", c.hex(), tr!("свой", "custom"))
                } else {
                    c.hex()
                });
            }
            busy.set(false);
        })
    };
    refresh();

    for r in rows.iter() {
        let (ctx2, busy2, refresh2, key) = (ctx.clone(), busy.clone(), refresh.clone(), r.key);
        r.button.connect_rgba_notify(move |b| {
            if busy2.get() {
                return;
            }
            ctx2.theme_set(key, Some(&from_rgba(&b.rgba()).hex()));
            refresh2();
        });
        let (ctx2, refresh2) = (ctx.clone(), refresh.clone());
        r.reset.connect_clicked(move |_| {
            ctx2.theme_set(key, None);
            refresh2();
        });
    }

    let c = ctx.clone();
    follow.connect_active_notify(move |sw| {
        if sw.is_active() {
            c.theme_set("extends", Some(BASE));
        } else {
            c.theme_set("extends", None);
        }
        refresh();
    });
    group
}

fn effective(t: &Theme, key: &str) -> Color {
    match key {
        "accent" => t.accent,
        "on_accent" => t.on_accent,
        "dim" => t.dim,
        "surface" => t.surface,
        "on_surface" => t.on_surface,
        "window_highlight" => t.window_highlight(),
        _ => t.crosshair(),
    }
}

fn spin(ctx: &CtxRef, key: &'static str, title: &str, (min, max, step): (f64, f64, f64), value: f64, digits: u32) -> adw::SpinRow {
    let row = adw::SpinRow::with_range(min, max, step);
    row.set_title(title);
    row.set_digits(digits);
    row.set_value(value);
    let c = ctx.clone();
    row.connect_value_notify(move |r| {
        let v = r.value();
        let json = if digits == 0 { format!("{}", v.round() as i64) } else { format!("{v:.1}") };
        c.theme_set(key, Some(&json));
    });
    row
}

fn toggle(ctx: &CtxRef, key: &'static str, title: &str, active: bool) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder().title(title).active(active).build();
    let c = ctx.clone();
    row.connect_active_notify(move |r| c.theme_set(key, Some(if r.is_active() { "true" } else { "false" })));
    row
}

fn shapes(ctx: &CtxRef, t: &Theme) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Рамка и подписи", "Frame and labels")).build();
    group.add(&spin(ctx, "border_width", tr!("Толщина рамки", "Border width"), (0.0, 10.0, 0.5), t.border_width as f64, 1));
    group.add(&spin(ctx, "handle_size", tr!("Размер маркеров", "Handle size"), (0.0, 20.0, 1.0), t.handle_size as f64, 0));
    group.add(&spin(ctx, "corner_radius", tr!("Скругление подписей", "Label corner radius"), (0.0, 20.0, 1.0), t.corner_radius as f64, 0));

    let font_row = adw::ActionRow::builder().title(tr!("Шрифт", "Font")).build();
    let font_btn = gtk::FontDialogButton::builder()
        .dialog(&gtk::FontDialog::builder().modal(true).build())
        .level(gtk::FontLevel::Family)
        .valign(gtk::Align::Center)
        .build();
    font_btn.set_font_desc(&pango::FontDescription::from_string(&t.font.family));
    let c = ctx.clone();
    font_btn.connect_font_desc_notify(move |b| {
        if let Some(family) = b.font_desc().and_then(|d| d.family()) {
            c.theme_set("font.family", Some(&serde_json::to_string(family.as_str()).unwrap_or_default()));
        }
    });
    font_row.add_suffix(&font_btn);
    font_row.set_activatable_widget(Some(&font_btn));
    group.add(&font_row);
    group.add(&spin(ctx, "font.size", tr!("Размер шрифта", "Font size"), (8.0, 32.0, 0.5), t.font.size as f64, 1));
    group.add(&toggle(ctx, "hints", tr!("Подсказка с клавишами внизу экрана", "Key hint bar at the bottom"), t.hints));
    group
}

fn magnifier(ctx: &CtxRef, t: &Theme) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Лупа", "Magnifier")).build();
    group.add(&toggle(ctx, "magnifier.enabled", tr!("Показывать лупу", "Show the magnifier"), t.magnifier.enabled));
    group.add(&spin(ctx, "magnifier.pixels", tr!("Сколько пикселей видно", "Pixels shown"), (3.0, 61.0, 2.0), t.magnifier.pixels as f64, 0));
    group.add(&spin(ctx, "magnifier.zoom", tr!("Увеличение", "Zoom"), (2.0, 32.0, 1.0), t.magnifier.zoom as f64, 0));
    group
}
