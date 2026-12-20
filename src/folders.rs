//! The server's folders behind the folder picker (`ui/folder-picker.slint`) of the save point forms, as Komga's file
//! browser.

use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::{AppWindow, FolderData, NamedFolder};

/// Numbers the listings asked, so that a late answer does not replace a later one.
static ASKED: AtomicU64 = AtomicU64::new(0);

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.global::<FolderData>().on_browse(bind!(app, |app, path| {
        browse(&app, path.trim().to_owned());
    }));
}

fn browse(app: &Rc<App>, path: String) {
    let Some(session) = app.session() else { return };
    let asked = ASKED.fetch_add(1, Ordering::Relaxed) + 1;
    let app = app.clone();
    // The picker asks as it is made: nothing is set before this returns.
    App::spawn(async move {
        let window = app.window();
        let data = window.global::<FolderData>();
        data.set_listed(Default::default());
        data.set_error(Default::default());
        let Some(result) = session.ask(|api| async move { api.directories(&path).await }).await else {
            return;
        };
        if ASKED.load(Ordering::Relaxed) != asked {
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
            Err(error) => data.set_error(session.failed(&error).into()),
        }
    });
}
