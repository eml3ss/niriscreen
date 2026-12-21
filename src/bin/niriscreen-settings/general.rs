//! "General" page: language, where and how files are saved, tray.

use adw::prelude::*;
use gtk::{gio, glib};
use niriscreen::config::Config;
use niriscreen::encode::Format;
use niriscreen::i18n::{self, Language};
use niriscreen::{paths, tr, tray};

use crate::CtxRef;

pub fn page(ctx: &CtxRef) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::new();
    page.add(&interface(ctx));
    page.add(&saving(ctx));
    page.add(&tray_group(ctx));
    page
}

fn interface(ctx: &CtxRef) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Интерфейс", "Interface")).build();

    const LANGS: [Language; 3] = [Language::Auto, Language::Ru, Language::En];
    let model = gtk::StringList::new(&[tr!("Как в системе", "System default"), "Русский", "English"]);
    let row = adw::ComboRow::builder().title(tr!("Язык", "Language")).model(&model).build();
    let current = ctx.cfg.borrow().language;
    row.set_selected(LANGS.iter().position(|l| *l == current).unwrap_or(0) as u32);
    let c = ctx.clone();
    row.connect_selected_notify(move |row| {
        let lang = LANGS[row.selected() as usize];
        if lang == c.cfg.borrow().language {
            return;
        }
        c.edit(|cfg| cfg.language = lang);
        i18n::init(lang);
        // Rebuild after this signal returns: the row being destroyed is the one emitting it.
        let c = c.clone();
        glib::idle_add_local_once(move || c.rebuild());
    });
    group.add(&row);
    group
}

fn saving(ctx: &CtxRef) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(tr!("Сохранение", "Saving"))
        .description(tr!(
            "Шаблон имени: %Y — год, %m — месяц, %d — день, %H, %M, %S — часы, минуты, секунды, {workflow} — идентификатор сценария. В буфер обмена всегда кладётся PNG: его понимают все приложения.",
            "File name pattern: strftime codes (%Y-%m-%d_%H-%M-%S) and {workflow} for the workflow ID. The clipboard always gets PNG, which every app can paste."
        ))
        .build();

    // Folder.
    let dir_row = adw::ActionRow::builder()
        .title(tr!("Папка", "Folder"))
        .subtitle(ctx.cfg.borrow().capture.save_dir.display().to_string())
        .subtitle_selectable(true)
        .build();
    let open = gtk::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text(tr!("Открыть папку", "Open folder"))
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let c = ctx.clone();
    open.connect_clicked(move |_| {
        let dir = paths::expand(&c.cfg.borrow().capture.save_dir);
        let _ = std::fs::create_dir_all(&dir);
        let uri = gio::File::for_path(&dir).uri();
        let _ = gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE);
    });
    let choose = gtk::Button::builder().label(tr!("Выбрать…", "Choose…")).valign(gtk::Align::Center).build();
    let c = ctx.clone();
    let dir_row_ref = dir_row.clone();
    choose.connect_clicked(move |_| {
        let dialog = gtk::FileDialog::builder().title(tr!("Папка для скриншотов", "Screenshots folder")).modal(true).build();
        let start = paths::expand(&c.cfg.borrow().capture.save_dir);
        if start.exists() {
            dialog.set_initial_folder(Some(&gio::File::for_path(&start)));
        }
        let c = c.clone();
        let row = dir_row_ref.clone();
        dialog.select_folder(Some(&c.window.clone()), gio::Cancellable::NONE, move |res| {
            let Ok(folder) = res else { return };
            let Some(path) = folder.path() else { return };
            // Keep it short and portable: ~/… when under $HOME.
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
            let shown = match path.strip_prefix(&home) {
                Ok(rest) if !home.as_os_str().is_empty() => std::path::Path::new("~").join(rest),
                _ => path,
            };
            row.set_subtitle(&shown.display().to_string());
            c.edit(|cfg| cfg.capture.save_dir = shown);
        });
    });
    dir_row.add_suffix(&open);
    dir_row.add_suffix(&choose);
    group.add(&dir_row);

    // File name pattern.
    let name = adw::EntryRow::builder()
        .title(tr!("Шаблон имени файла", "File name pattern"))
        .text(&ctx.cfg.borrow().capture.filename)
        .show_apply_button(true)
        .build();
    let c = ctx.clone();
    name.connect_apply(move |row| {
        let text = row.text().trim().to_string();
        if text.is_empty() {
            row.set_text(&c.cfg.borrow().capture.filename);
            return;
        }
        c.edit(|cfg| cfg.capture.filename = text);
        c.toast(&niriscreen::trf!(
            "Пример: {}",
            "Example: {}",
            niriscreen::pipeline::file_name(&c.cfg.borrow(), "region")
        ));
    });
    group.add(&name);

    // Format + quality.
    let labels: Vec<&str> = Format::ALL.iter().map(|f| f.label()).collect();
    let fmt = adw::ComboRow::builder()
        .title(tr!("Формат", "Format"))
        .model(&gtk::StringList::new(&labels))
        .build();
    let current = ctx.cfg.borrow().capture.format;
    fmt.set_selected(Format::ALL.iter().position(|f| *f == current).unwrap_or(0) as u32);

    let quality = adw::SpinRow::with_range(1.0, 100.0, 1.0);
    quality.set_title(tr!("Качество", "Quality"));
    quality.set_subtitle(tr!("100 — без потерь", "100 = lossless"));
    quality.set_value(ctx.cfg.borrow().capture.quality as f64);
    quality.set_sensitive(current.has_quality());

    let c = ctx.clone();
    let q = quality.clone();
    fmt.connect_selected_notify(move |row| {
        let f = Format::ALL[row.selected() as usize];
        q.set_sensitive(f.has_quality());
        c.edit(|cfg| cfg.capture.format = f);
    });
    let c = ctx.clone();
    quality.connect_value_notify(move |row| {
        let v = row.value().round().clamp(1.0, 100.0) as u8;
        if v != c.cfg.borrow().capture.quality {
            c.edit(|cfg| cfg.capture.quality = v);
        }
    });
    group.add(&fmt);
    group.add(&quality);

    group.add(&switch(
        ctx,
        tr!("Панель инструментов на экране выделения", "Toolbar on the selection screen"),
        tr!(
            "Стрелки, текст, размытие, пикселизация прямо на экране; выделение области делает снимок",
            "Arrows, text, blur, pixelate right on the screen; selecting a region captures it"
        ),
        ctx.cfg.borrow().capture.editor,
        |cfg, v| cfg.capture.editor = v,
    ));
    group.add(&switch(
        ctx,
        tr!("Подсветка окна под курсором", "Highlight the window under the cursor"),
        tr!(
            "Клик по окну снимает его. Без подсветки клик снимает весь монитор",
            "A click captures that window. Without it a click captures the whole monitor"
        ),
        ctx.cfg.borrow().capture.window_snap,
        |cfg, v| cfg.capture.window_snap = v,
    ));
    group.add(&switch(
        ctx,
        tr!("Курсор на снимке", "Include the cursor"),
        tr!(
            "Для всех снимков; при выделении области переключается кнопкой на панели (K)",
            "For every capture; when selecting a region the toolbar button (K) switches it"
        ),
        ctx.cfg.borrow().capture.show_cursor,
        |cfg, v| cfg.capture.show_cursor = v,
    ));
    group.add(&switch(
        ctx,
        tr!("История", "History"),
        tr!("Список последних снимков в меню трея", "Recent captures in the tray menu"),
        ctx.cfg.borrow().history,
        |cfg, v| cfg.history = v,
    ));
    group
}

fn tray_group(ctx: &CtxRef) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Трей", "Tray")).build();
    let row = adw::SwitchRow::builder()
        .title(tr!("Запускать вместе с niri", "Start with niri"))
        .subtitle(tr!("Добавляет автозапуск в настройки niri", "Adds spawn-at-startup to the niri config"))
        .active(ctx.cfg.borrow().tray.autostart)
        .build();
    let c = ctx.clone();
    row.connect_active_notify(move |row| {
        let on = row.is_active();
        c.edit(|cfg| cfg.tray.autostart = on);
        c.sync_binds();
        if on {
            // spawn-at-startup only runs at login; start it now too (a second one exits).
            let _ = tray::start_detached();
        }
    });
    group.add(&row);

    let row = adw::SwitchRow::builder()
        .title(tr!("Показывать иконку в трее", "Show tray icon"))
        .subtitle(tr!(
            "Без неё niriscreen работает в фоне. Вернуть иконку можно и повторным запуском из меню приложений",
            "Without it niriscreen keeps running in the background. Starting it from the app launcher again also brings the icon back"
        ))
        .active(ctx.cfg.borrow().tray.icon)
        .build();
    let c = ctx.clone();
    row.connect_active_notify(move |row| {
        let on = row.is_active();
        // Also called when the switch follows a change made elsewhere.
        if Config::load().is_ok_and(|cfg| cfg.tray.icon != on) {
            c.edit(|cfg| cfg.tray.icon = on);
        }
    });
    // The tray's own menu and the launcher change it too.
    let file = gio::File::for_path(paths::config_file());
    if let Ok(monitor) = file.monitor_file(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE) {
        let r = row.downgrade();
        monitor.connect_changed(move |_, _, _, _| {
            if let (Some(row), Ok(cfg)) = (r.upgrade(), Config::load()) {
                row.set_active(cfg.tray.icon);
            }
        });
        row.connect_destroy(move |_| {
            monitor.cancel(); // keeps the monitor alive until then
        });
    }
    group.add(&row);

    let row = adw::SwitchRow::builder()
        .title(tr!("Быстрый запуск", "Fast start"))
        .subtitle(tr!("Держит скриншотер наготове, пока работает трей (около 30 МБ памяти)", "Keeps a capture ready while the tray runs (about 30 MB of memory)"))
        .active(ctx.cfg.borrow().tray.standby)
        .build();
    let c = ctx.clone();
    row.connect_active_notify(move |row| {
        let on = row.is_active();
        c.edit(|cfg| cfg.tray.standby = on);
    });
    group.add(&row);
    group
}

fn switch(
    ctx: &CtxRef,
    title: &str,
    subtitle: &str,
    active: bool,
    set: impl Fn(&mut niriscreen::config::Config, bool) + 'static,
) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder().title(title).subtitle(subtitle).active(active).build();
    let c = ctx.clone();
    row.connect_active_notify(move |row| {
        let v = row.is_active();
        c.edit(|cfg| set(cfg, v));
    });
    row
}
