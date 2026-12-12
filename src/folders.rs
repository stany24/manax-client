//! The server's folders behind the folder picker (`ui/folder-picker.slint`) of the save point forms, as Komga's file
//! browser.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::App;
use crate::runtime::background;
use crate::{AppWindow, FolderData, NamedFolder};

/// Numbers the listings asked, so that a late answer does not replace a later one.
static ASKED: AtomicU64 = AtomicU64::new(0);

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let weak = Rc::downgrade(app);
    window.global::<FolderData>().on_browse(move |path| {
        if let Some(app) = weak.upgrade() {
            browse(&app, path.trim().to_owned());
        }
    });
}

fn browse(app: &Rc<App>, path: String) {
    let Some(api) = app.api() else { return };
    let asked = ASKED.fetch_add(1, Ordering::Relaxed) + 1;
    let session = api.clone();
    let app = app.clone();
    // The picker asks as it is made: nothing is set before this returns.
    App::spawn(async move {
        let window = app.window();
        let data = window.global::<FolderData>();
        data.set_listed(Default::default());
        data.set_error(Default::default());
        let result = background(async move { api.directories(&path).await }).await;
        if ASKED.load(Ordering::Relaxed) != asked || !app.api().is_some_and(|api| Arc::ptr_eq(&api, &session)) {
            return;
        }
        match result {
            Ok(listing) => {
                let folders: Vec<NamedFolder> = listing
                    .directories
                    .into_iter()
                    .map(|folder| NamedFolder {
                        name: folder.name.into(),
                        path: folder.path.into(),
                    })
                    .collect();
                data.set_available(true);
                data.set_parent(listing.parent.unwrap_or_default().into());
                data.set_folders(ModelRc::from(Rc::new(VecModel::from(folders))));
                data.set_listed(listing.path.into());
            }
            Err(error) if matches!(error.status().map(|status| status.as_u16()), Some(404 | 405)) => {
                data.set_available(false);
            }
            Err(error) => data.set_error(app.failed(&error).into()),
        }
    });
}
