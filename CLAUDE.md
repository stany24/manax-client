# manax-client

Slint desktop client.

- UI: [ui/](ui/), compiled by [build.rs](build.rs). Slint 1.19: scroll properties are `content-*` (not `viewport-*`).
- Language: [src/language.rs](src/language.rs). Texts in English with `@tr` in `ui/` (no default context), French in [translations/fr/LC_MESSAGES/manax-client.po](translations/fr/LC_MESSAGES/manax-client.po), bundled by `build.rs`. Slint starts on the OS language if bundled, else English; picker on the sign-in screen (`slint::select_bundled_translation`), not saved yet. Rust never sets display text: it sets keys (`ErrorCode` names, `ApiError::key`, states like `Loading`) that `Texts.text` in [ui/texts.slint](ui/texts.slint) translates in the views, unknown keys as "Unexpected error". Tests fail on an `ErrorCode` without a text, an untranslated `@tr` or an unused translation; keep `.po` entries one line each.
- State: [src/app.rs](src/app.rs). `App` lives on the UI thread only.
- Pages: [src/navigation.rs](src/navigation.rs), history in [src/history.rs](src/history.rs). Each history entry is a `Page` that owns its state (models, scroll position); one Slint view per kind of page, bound to the current page in `opened` and saved/released in `closed`. Callbacks act on `app.current_*()`; background work holds a `Weak` to its page and only writes window properties when its page is current.
- Sidebar: [src/sidebar.rs](src/sidebar.rs), [ui/sidebar.slint](ui/sidebar.slint). Entries gated by `api/me/permissions`; pages not built yet open a placeholder. Light/dark toggle sets `Palette.color-scheme`, not saved yet.
- Sign-in: [src/app.rs](src/app.rs), [src/login_store.rs](src/login_store.rs). `login.json` in the data folder (0600, written then renamed): address and username always, the refresh token only with "Remember me". Resumed with `api/auth/resume` at start; each rotated token is saved from `ManaxApi::refresh_token_changes`; the saved session is forgotten on sign-out and when the server refuses it (only if still the one this instance saved). Sign out and sign out everywhere at the bottom of the sidebar.
- Mouse back/forward: caught from winit in [src/main.rs](src/main.rs) (`unstable-winit-030` feature), since Slint items grab every button.
- Threads: [src/runtime.rs](src/runtime.rs). Work runs on tokio via `background`/`compute`, awaited from `App::spawn` (`slint::spawn_local`), and comes back to the UI thread.
- Images: [src/images.rs](src/images.rs). Decoded off the UI thread at their displayed size.
- Screens: [src/series.rs](src/series.rs) (virtualized grid, posters loaded around the screen), [src/chapters.rs](src/chapters.rs), [src/reader.rs](src/reader.rs) (layout from page sizes first, nearest pages loaded first, far ones released; suspended when closed).
- Files: [src/storage.rs](src/storage.rs). `dirs::config_dir()/manax-client` (not the C# `ManaxClient`), or `MANAX_CLIENT_DATA_DIR`.
- Logs: [src/logs.rs](src/logs.rs). Console (`RUST_LOG`, default info) and the library's `log_files` in `logs/` (7 days, info and above only: HTTP crates name the server in debug lines). Panics are logged; pages log `opened`/`closed`, popups must do the same when added.
