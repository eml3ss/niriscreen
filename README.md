# niriscreen

Скриншотер в духе ShareX для [niri](https://github.com/YaLTeR/niri), написан на Rust. Прототип.

- Выделение области на стоп-кадре, привязка к окнам, лупа с пипеткой
- Горячие клавиши через привязки niri, без своего перехвата клавиатуры
- PNG, JPEG XL, AVIF, WebP; сохранение, буфер обмена, уведомления, своя команда
- Тема в JSON, применяется на лету; при желании цвета берутся из палитры noctalia
- Значок в трее и окно настроек на GTK4 + libadwaita, которое не висит в фоне
- Русский и английский интерфейс

## Как устроено

```
niri (клавиши) ──spawn──▶ niriscreen run <workflow>
                              │
             ┌────────────────┼──────────────────────────┐
             ▼                ▼                          ▼
   niri/ipc.rs          capture/screencopy.rs     config.rs (workflow → capture + tasks)
   окна, мониторы,      wlr-screencopy, все выходы
   фокус                стоп-кадр до показа экрана выделения
             │                │
             └──────▶ overlay/ (layer-shell на каждый выход)
                       render.rs · text.rs · handlers.rs
                       ▲
                       │ theme/watch.rs (notify): правка theme.json → перерисовка
                              │
                              ▼
                       pipeline.rs: save · clipboard · clipboard-path · notify · command
                       + history.jsonl, last-region.json
```

- **Процессы.** Каждое нажатие запускает отдельный `niriscreen run …`: сначала стоп-кадр, потом экран выделения поверх него (как в ShareX), потом задачи. В фоне живёт только трей (`niriscreen tray`, ~14 МБ, без GTK). Окно настроек — отдельный бинарник `niriscreen-settings` на GTK4 + libadwaita: трей запускает его по клику, и процесс завершается сразу после закрытия окна. Ядро вынесено в библиотеку (`src/lib.rs`), её используют оба бинарника, а GTK линкует только `niriscreen-settings`.
- **Клавиши живут в niri.** niriscreen сам ничего не перехватывает. `binds` читает настройки niri начиная с `config.kdl` и проходит по всем `include`, поэтому одинаково работает и с конфигом, разбитым на файлы (как в CachyOS), и с одним `config.kdl`. `binds sync` пишет `~/.config/niri/niriscreen.kdl` из сценариев и один раз дописывает в конец `config.kdl` строку `include`. Изменение транзакционное: если niri уже был с ошибками, ничего не трогается, а если `niri validate` отвергает результат (например, niri слишком старый и не знает `include`), прежние файлы возвращаются. Сочетания, которые niri уже использует (в стандартном конфиге это Print, Ctrl+Print и Alt+Print), пропускаются. При `override_conflicts = true` они всё равно привязываются: наш файл подключается последним и побеждает, а чужие привязки остаются нетронутыми.
- **Раскладка не важна.** Клавиши C, F и M в экране выделения и запись сочетаний в настройках определяют букву по латинскому символу, а для русской и других нелатинских раскладок — по физической клавише, как сам niri.
- **Тема — это JSON**, все поля необязательные, и одна тема может наследовать другую через `"extends"`. Пока открыт экран выделения, отслеживаются все файлы цепочки, и любая правка применяется сразу. Если файл временно невалиден (на середине правки), остаётся предыдущая тема.

## Файлы

| | |
|---|---|
| `~/.config/niriscreen/config.toml` | язык, сценарии, папка, шаблон имени, формат, трей |
| `~/.config/niriscreen/theme.json` | размеры и свои переопределения, `extends` → noctalia.json |
| `~/.config/niriscreen/noctalia.json` | только цвета, пишет noctalia (не править руками) |
| `~/.config/niri/niriscreen.kdl` | привязки клавиш и автозапуск трея; генерируется `binds sync` и окном настроек |
| `~/.local/state/niriscreen/` | history.jsonl, last-region.json |

## Команды

```
niriscreen run region              # то, что вызывает niri
niriscreen tray                    # иконка в трее (обычно запускает сам niri)
niriscreen settings                # окно настроек
niriscreen capture screen|all|window|region|last-region [-d 3]
niriscreen theme                   # тема с подставленными значениями по умолчанию
niriscreen theme accent '#f5c2e7'  # меняет и открытый экран выделения
niriscreen theme set magnifier.zoom 12
niriscreen theme unset accent      # снова брать акцент из базовой темы
niriscreen binds                   # сценарии ↔ привязки niri, конфликты
niriscreen binds sync [--dry-run] [--add-include]
niriscreen history
```

## Трей и настройки

Иконка в трее — белый глиф (`icon::TRAY_SVG`), от палитры не зависит. ЛКМ снимает область.
В меню: все сценарии, папка со скриншотами, последние снимки, настройки, выход.
Трей отслеживает `config.toml`, поэтому подписи и язык обновляются на лету.

В окне настроек любое изменение сразу пишется в файлы: в `config.toml`, в `theme.json`
(открытый экран выделения перерисовывается) и, если менялись клавиши, в настройки niri. Клавиша
записывается нажатием. На это время окно отключает горячие клавиши niri (keyboard-shortcuts-inhibit),
чтобы уже занятые клавиши вроде Print доходили до окна.

## Форматы и язык

`capture.format`: `png`, `jxl` (libjxl), `avif` (libavif), `webp` (libwebp).
`capture.quality` 1–100, при 100 — без потерь. В буфер обмена всегда кладётся PNG, а расширение
файла берётся из формата. Скриншот экрана 1080p кодируется в любом формате меньше чем за 0.4 с.

`language = "auto" | "ru" | "en"`. `auto` смотрит `LC_ALL` / `LC_MESSAGES` / `LANG`.
Строки лежат рядом с кодом парами `tr!("…", "…")`.

## Экран выделения

Тяни: область · клик по окну: окно · клик по пустому месту / Enter / F: весь экран ·
C: скопировать цвет под курсором · M: лупа · ПКМ: сбросить выделение / выйти · Esc: отмена.

## Тема

```json
{
  "accent": "#89b4fa",
  "on_accent": "#11111b",
  "dim": "#0000008c",
  "surface": "#1e1e2eeb",
  "on_surface": "#cdd6f4",
  "window_highlight": null,
  "crosshair": null,
  "border_width": 2.0,
  "handle_size": 7.0,
  "corner_radius": 6.0,
  "font": { "family": "sans-serif", "size": 13.0 },
  "magnifier": { "enabled": true, "pixels": 15, "zoom": 8 },
  "hints": true
}
```

`"extends": "noctalia.json"` подмешивает базовую тему (глубокое слияние, побеждает текущий файл).
Если базового файла нет, он считается пустым.

`window_highlight` и `crosshair` по умолчанию берутся от `accent` (18% и 45% прозрачности).
Цвета: `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`.

## Цвета от noctalia (необязательно)

Если у тебя [noctalia](https://noctalia.dev), цвета экрана выделения могут следовать палитре
обоев. Шаблон лежит в [`assets/noctalia/niriscreen-theme.json.in`](assets/noctalia/niriscreen-theme.json.in).
Скопируй его в `~/.config/noctalia/templates/` и добавь в `~/.config/noctalia/config.toml`:

```toml
[theme.templates.user.niriscreen]
input_path = "$XDG_CONFIG_HOME/noctalia/templates/niriscreen-theme.json.in"
output_path = "$XDG_CONFIG_HOME/niriscreen/noctalia.json"
```

Затем выполни `noctalia msg config-reload && noctalia msg templates-apply` и включи
«Цвета из noctalia» в настройках (раздел «Вид») или выполни `niriscreen theme set extends noctalia.json`.

При каждой смене палитры noctalia переписывает `noctalia.json`, в котором только цвета: акцент — `primary`,
текст на нём — `on_primary`, затемнение — `surface_container_lowest`, панели — `surface_container`.
`theme.json` наследует этот файл, поэтому размеры и цвета, заданные через `theme set` или
настройки, не затираются.

## Сборка

Нужны системные libjxl, libavif, libwebp, GTK 4.18+, libadwaita 1.7+ и libclang (для bindgen).

```
cargo install --path .     # ставит niriscreen и niriscreen-settings
niriscreen init            # настройки и иконка приложения
niriscreen binds sync --add-include
```

## Ограничения прототипа

- При дробном масштабе экран выделения рисуется в логическом разрешении (может быть мыльно), но сам снимок всегда в полном разрешении.
- Выделение не может переходить с одного монитора на другой.
- Нет редактора (стрелки, размытие): пока можно повесить задачу `{ command = "satty -f {path}" }`.

## Лицензия

GPL-3.0-or-later, см. [LICENSE](LICENSE).
