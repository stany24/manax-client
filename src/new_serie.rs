//! A new serie, from the button beside the tabs of the home page: its title asked, then its page opened, where the
//! rest is filled in. The auto upload creates them too, from the popup picking a folder's serie.

use std::rc::Rc;

use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieCreateDto;
use slint::ComponentHandle;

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
    let popup = Popup::checked(
        PopupKind::NewSerie,
        NameForm(String::new()),
        |title| Some(SerieCreateDto { title }).filter(|serie| !serie.title.is_empty()),
        |api, serie| async move {
            let id = api.create_serie(&serie).await?;
            Ok((id, serie.title))
        },
    )
    .then(|app, (id, title), open| {
        if open {
            app.open_page(Page::Serie(SeriePage::new(app, id, title)));
        }
    });
    popup::open(app, popup);
}
