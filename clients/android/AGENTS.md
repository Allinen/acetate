# Android UI Guide

Pure **Jetpack Compose + Material 3** (no XML layouts, Fragments, ViewModels, or Navigation library). All app code lives in `app/src/main/kotlin/io/github/allinen/acetate/`.

## Reuse Check

Before adding a new composable, dialog, overlay, form header, list row, or state holder, check the table below and name the existing helpers you will reuse. If none fit, extend the existing helper or explain why a new one is needed.

## Need X -> Use Y

| Need | Use |
| --- | --- |
| Navigation & page stack | `model.pages` (`Page.*` sealed interface) in `AcetateApp.kt` (rendered by `Root.kt`) |
| Full-screen overlays | `model.form` (`FormRef.*`), `model.editor`, `model.reorder`, `model.video`, `model.nowPlaying` in `AcetateApp.kt` |
| Reactive core reads | Key `remember(...)` on the matching `Model.*Version` counter (`catalogVersion`, `marksVersion`, `playlistsVersion`, `detailsVersion`, `downloadsVersion`, `playerVersion`, `accountVersion`, `editorVersion`) |
| Page scaffold & back bar | `PageScaffold(model, title)` in `Pages.kt` (sets `contentWindowInsets = WindowInsets(0)` because `Root.kt` consumes the bottom bar inset) |
| Full-screen form frame | `FormFrame` in `Forms.kt` (Cancel/Title/Save bar, dirty `BackHandler`, discard dialog, `safeDrawing` + `imePadding`) |
| Colors & typography | `Palette.*` or `MaterialTheme.colorScheme.*` in `Theme.kt` (no hardcoded hex colors — `Themes.kt` switches themes live) |
| Large paged lists & rows | `Rows<T>`, `AlbumList`, `ArtistList`, `TrackList`, `AlbumItem`, `ArtistItem`, `TrackItem`, `TrackMenu` in `Lists.kt` |
| Simple 2-line list row | `ListLine` in `Playlists.kt` |
| Cover art loading | `Cover(model, key, size)` in `Lists.kt` (local-file fallback + `Authorization` header) |
| Duration formatting | `duration(ms: Long)` in `Lists.kt`; `speedText(bytesPerSecond)` in `DownloadService.kt` |
| Query field & suggestion chips | `LineField`, `Suggestions` in `Search.kt` |
| Auto-focused dialog input | `FocusedField` in `Media.kt` |
| Stars & half-star rating | `rememberMark`, `StarToggle`, `RatingBar` in `Marks.kt` |
| Section header | `SectionHeader` in `TrackPage.kt` |
| Entity nav & artist links | `openArtist`, `openAlbum`, `openTrack`, `ArtistLine` in `TrackPage.kt` |
| Offline pin toggle & status | `DownloadButton`, `rememberDownloaded` in `Downloads.kt` |
| Notes & image picking | `NotesSection`, `readImage`, `rememberImagePicker` in `Media.kt` |
| Revision history & muted text | `HistorySection`, `Muted` in `History.kt` |
| Sharing | `ShareDialog`, `shareText` in `Share.kt` |
| Extras / video button | `ExtrasButton`, `ExtrasButtonOf`, `ExtrasDialog` in `Extras.kt` |
| Drag-to-reorder overlay | Populate `ReorderSpec` and set `model.reorder` (`Reorder.kt`) |
| Multi-select action bar | `SelectionBar` in `Selection.kt` |

## Reference Screens

- **`Groupings.kt` (`GroupingsScreen` / `GroupingScreen`)**: standard page layout using `PageScaffold`, `LazyColumn`, `remember(id, model.catalogVersion)`, `FilterChip`, `ListLine`, `AlbumItem`/`TrackItem`, `Muted`, `Palette`, and `ExtrasButtonOf`.
- **`Forms.kt` (`AlbumFormScreen` + `FormFrame`)**: standard full-screen overlay form with dirty-state `BackHandler`, discard dialog, `safeDrawing` + `imePadding`, coroutine saves, and stale-conflict handling.

## Known Drift (Do Not Copy)

- `CoversScreen` (`Media.kt`), `ReorderScreen` (`Reorder.kt`), and `EditorScreen` (`Editor.kt`) hand-roll the Cancel/Title/Save bar and discard dialog instead of using `FormFrame` (`Forms.kt`).
- `AlbumScreen` (`Pages.kt`) renders numbered track rows inline instead of extending `TrackItem` (`Lists.kt`).
- `Editor.kt` (`Pill`) and `Search.kt` (`Suggestions` inline chip) duplicate `FormPill` (`Forms.kt`).
- `Player.kt` has a private `clock(ms: Long)` duplicating `duration(ms: Long)` (`Lists.kt`).
- `Search.kt` has a private `Header` duplicating `SectionHeader` (`TrackPage.kt`).
