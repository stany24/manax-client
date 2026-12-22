//! A new serie, from the button beside the tabs of the home page: its title asked, then its page opened, where the
//! rest is filled in. The auto upload creates them too, from the popup picking a folder's serie.

use std::rc::Rc;

use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieCreateDto;
use slint::ComponentHandle;
use tokio::sync::mpsc;

use crate::app::{App, bind};
use crate::navigation::Page;
use crate::popup::{self, NameForm, Popup};
use crate::serie_page::SeriePage;
use crate::{AppWindow, BrowseData, PopupKind};

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window.global::<BrowseData>().on_create_serie(bind!(app, |app| {
        create(&app);
    }));
}

/// Shows the button when the user may create a serie.
pub fn show(app: &App) {
    let can = app.store().can(Permission::WriteSeries);
    app.window().global::<BrowseData>().set_can_create_serie(can);
}

fn create(app: &Rc<App>) {
    let (sender, mut created) = mpsc::unbounded_channel();
    let popup = Popup::checked(
        PopupKind::NewSerie,
        NameForm(String::new()),
        |title| Some(SerieCreateDto { title }).filter(|serie| !serie.title.is_empty()),
        move |api, serie| {
            let sender = sender.clone();
            async move {
                let title = serie.title.clone();
                let id = api.create_serie(&serie).await?;
                let _ = sender.send((id, title));
                Ok(())
            }
        },
    );
    popup::open(app, popup);
    let app = app.clone();
    App::spawn(async move {
        // None when the popup was cancelled or closed with its page.
        if let Some((id, title)) = created.recv().await {
            app.open_page(Page::Serie(SeriePage::new(&app, id, title)));
        }
    });
}
