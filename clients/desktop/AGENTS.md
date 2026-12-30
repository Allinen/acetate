# Desktop UI Guide

egui desktop client (`clients/desktop/src/ui/`). Keep views thin and route cross-page, playback, mark, playlist, and edit-mode side effects through `Action` + `shell.act(...)` in `src/ui/mod.rs`.

## Reuse Check

Before adding a new widget, modal, text input, async loader, selection state, track list, or commandline helper, check the table below and name the existing modules you will reuse. If none fit, extend the existing module or explain why a new one is needed.

## Need X -> Use Y

| Need | Use |
| --- | --- |
| Colors, fonts, symbols | `theme::PALETTE` (`P`), `theme::on_surface`, `theme::font`/`medium`/`semibold`/`bold` in `src/ui/theme.rs` (no hardcoded hex colors; call `theme::on_surface(ui)` inside `P.surface` cards/modals; use `×`, not `✕` — checked by `the_symbols_used_exist_in_the_fonts`) |
| Icons, buttons, chips, links, menus, ratings, list navigation | `Icon`, `icon_button`, `toggle_button`, `primary_button`, `chip`, `chip_morph`, `link`, `item_menu`, `star_button`, `rating`, `move_selection`, `clock`, `length` in `src/ui/widgets.rs` |
| Page heading & list filters | `views::heading`, `views::filter`, `views::filter_with_pins`, `views::filter_field`, `views::artist_links` in `src/ui/views/mod.rs` |
| Centered dimmed modal | `modal::show(ctx, id, title, size, add)` in `src/ui/modal.rs` (uses `Order::Middle` veil + `Order::Foreground` panel so dropdowns open in front; set `shell.modal_open = true`) |
| Search / filter / commandline key handling | `field::keeps_esc` + `field::keys(ctx, id, text, rules)` in `src/ui/field.rs` (don't use bare `TextEdit::singleline` for navigable fields) |
| Commandline input, chips & suggestions | `edit::commandline::CommandLine`, `list`, `would_do`, `chips` in `src/ui/edit/commandline.rs`; register schemas in `src/ui/commands.rs` (synced with `docs/commands.md`) |
| Inline catalog fuzzy search | `edit::inline_search::InlineSearch` in `src/ui/edit/inline_search.rs` |
| Shared editing sections & pickers | `src/ui/edit/` (`PickKind`, `Picker`, `SaveState`, `album_form.rs`, `artist_form.rs`, `cover_list.rs`, `credits.rs`, `extras.rs`, `lyrics.rs`, `lyrics_sync.rs`, `notes.rs`, `og_file.rs`, `part_of.rs`, `sources.rs`, `track_order.rs`, `versions.rs`) |
| Track lists & bulk actions | `views::track_table::TrackTable` (`src/ui/views/track_table.rs`) + `views::marking` (`src/ui/views/marking.rs`) |
| Multi-row selection | `selection::Selection<K>` keyed by entity ID in `src/ui/selection.rs` (survives sorting/filtering and handles Shift-ranges) |
| Background async reads / writes | `task::Task<T>` (`start` for abortable reads, `send` for writes) and `task::Fetched<T>` in `src/ui/task.rs` |
| Cover art loading & cache | `covers::Covers` / `Original` (`src/ui/covers.rs`) and `Shell::cover*` helpers in `src/ui/mod.rs` |
| External file intake / dialogs | `src/ui/files.rs` (`given`, `clipboard_files`, `choose`, `choose_folder`) |
| Share link dialog | `share::ShareDialog` in `src/ui/share.rs` |
| Toasts & message log | `messages::Messages` in `src/ui/messages.rs` |
| Keyboard help overlay | `keymap::GROUPS` / `keymap::overlay` in `src/ui/keymap.rs` |
| Cross-page / playback actions | `Action` enum + `shell.act(...)` in `src/ui/mod.rs` |

## Reference Views

- **`src/ui/views/groupings.rs`**: concise browse view showing `views::heading`, `views::filter`, `widgets::chip`, `widgets::move_selection`, `Task`, virtualized `ScrollArea::show_rows`, `Action::Go`/`Action::RefreshLibrary`, `theme::PALETTE`, and `edit_mode` gating.
- **`src/ui/views/changes.rs`**: concise server-backed paginated list showing `Task::start_with`, `shell.account.can(...)`, `widgets::chip`, `widgets::link`, `Action::Go`, and loading/empty/error states.
- **`src/ui/share.rs`**: concise modal + commandline example using `modal::show` and `edit::commandline::CommandLine`.

## Known Drift (Do Not Copy)

- `src/ui/keymap.rs` and `src/ui/messages.rs` hand-roll dimmed `Area` overlays instead of `modal::show` (because click-outside closes them). Don't copy this for dialogs containing dropdowns/menus — `Order::Tooltip` draws behind popups.
- `src/ui/edit/inline_search.rs` renders its own suggestion dropdown instead of reusing `edit::commandline::list`.
- `src/ui/watch.rs` defines a private `clock(seconds: f64)` duplicating `widgets::clock(d: Duration)`.
- Private `capitalized()` helpers are duplicated across `src/ui/commands.rs`, `src/ui/views/groupings.rs`, `src/ui/views/to_extra.rs`, `src/ui/views/track.rs`, `src/ui/views/palette.rs`, and `src/ui/views/review_proposals.rs`.

## UI Screenshots & Verification

Do not use external screenshot tools (e.g., Spectacle) or OS-level keyboard/mouse simulation. Debug builds include an in-app control socket and screenshot harness (`src/ui/shots.rs`, stripped from release builds) driven by `scripts/ui-shot.py`.

Always test against the local demo/dev server (`127.0.0.1` / `localhost`, see `scripts/reset-demo-db.sh`), never a production instance. `scripts/ui-shot.py` enforces loopback-only server URLs and isolates state under `ACETATE_ROOT=./demo-client`.

```bash
cargo build --manifest-path clients/desktop/Cargo.toml
scripts/ui-shot.py start --login
scripts/ui-shot.py list artists
scripts/ui-shot.py go artist:0
scripts/ui-shot.py shot /tmp/artist.png
scripts/ui-shot.py stop
```

Run `scripts/ui-shot.py --help` for all commands (`state`, `tab`, `edit`, `keys`, `palette`, `messages`, `theme`, `resize`, `scroll`, `click`, `key`, `type`, `action`, `back`, `forward`, `raw`).
