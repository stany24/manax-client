# manax-client

Slint desktop client.

- UI: [ui/](ui/), compiled by [build.rs](build.rs). Slint 1.19: scroll properties are `content-*` (not `viewport-*`).
- State: [src/app.rs](src/app.rs). `App` lives on the UI thread only.
- Threads: [src/runtime.rs](src/runtime.rs). Work runs on tokio via `background`/`compute`, awaited from `App::spawn` (`slint::spawn_local`), and comes back to the UI thread.
- Images: [src/images.rs](src/images.rs). Decoded off the UI thread at their displayed size.
- Screens: [src/series.rs](src/series.rs) (virtualized grid, posters loaded around the screen), [src/chapters.rs](src/chapters.rs), [src/reader.rs](src/reader.rs) (layout from page sizes first, nearest pages loaded first, far ones released).
