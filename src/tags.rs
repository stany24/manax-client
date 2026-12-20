//! The tags page: a card per tag, searched and sorted, leading to its series; created, edited and deleted from there.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use manax_library::dto::permission::Permission;
use manax_library::dto::tag::{TagCreateDto, TagDto, TagUpdateDto};
use slint::{Color, ComponentHandle, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::browse::BrowsePage;
use crate::models::patch;
use crate::navigation::Page;
use crate::popup::{self, Form, Popup};
use crate::store::{Change, Domain, Stage};
use crate::ui_int::{from_ui, to_ui};
use crate::view::{self, View};
use crate::{AppWindow, PopupData, PopupKind, TagRow, TagsData, collate};

/// The color of a new tag, blue.
const NEW_COLOR: u32 = 0xff00_00ff;

pub struct TagsPage {
    state: RefCell<TagsState>,
}

#[derive(Default)]
struct TagsState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    search: String,
    sort: Sort,
    rows: Rc<VecModel<TagRow>>,
}

/// The numbers are the ones of the sort choices, in `ui/tags.slint`.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Sort {
    #[default]
    Name = 0,
    /// The most series first.
    Series = 1,
}

impl TagsPage {
    /// Follows the store as long as it lives.
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let page = Rc::new(Self {
            state: RefCell::default(),
        });
        view::subscribe(app, &page);
        page
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<TagsData>();

    data.on_search_edited(bind!(app, |app, text| {
        let Some(Page::Tags(page)) = app.current_page() else {
            return;
        };
        page.state.borrow_mut().search = text.into();
        render(&app, &page);
    }));

    data.on_sort_by(bind!(app, |app, index| {
        let Some(Page::Tags(page)) = app.current_page() else {
            return;
        };
        page.state.borrow_mut().sort = if from_ui::<usize>(index) == Sort::Series as usize {
            Sort::Series
        } else {
            Sort::Name
        };
        render(&app, &page);
    }));

    data.on_show_series(bind!(app, |app, id| {
        app.open_page(Page::Browse(BrowsePage::tagged(&app, i64::from(id))));
    }));

    data.on_create(bind!(app, |app, name| {
        let form = TagForm {
            name: name.into(),
            color_argb: NEW_COLOR.cast_signed(),
            age_rating_id: None,
        };
        let popup = Popup::checked(PopupKind::Tag, form, tag_of, |api, tag| async move {
            api.create_tag(&tag).await.map(drop)
        });
        popup::open(&app, popup);
    }));

    data.on_edit(bind!(app, |app, id| {
        let Some(tag) = tag(&app, i64::from(id)) else { return };
        edit(&app, &tag);
    }));

    data.on_delete(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(tag) = tag(&app, id) else { return };
        let popup = Popup::confirmation(PopupKind::DeleteTag, &tag.name, move |api| async move {
            api.delete_tag(id).await
        });
        popup::open(&app, popup);
    }));

    let popup_data = window.global::<PopupData>();
    popup_data.on_hex_edited(bind!(app, |app| {
        let window = app.window();
        let data = window.global::<PopupData>();
        if let Some(color) = parse_color(&data.get_hex(), data.get_color().alpha()) {
            data.set_color(color);
        }
        popup::revalidate(&app);
    }));
    popup_data.on_pick_color(bind!(app, |app, picked| {
        let window = app.window();
        let data = window.global::<PopupData>();
        let color = Color::from_argb_u8(data.get_color().alpha(), picked.red(), picked.green(), picked.blue());
        data.set_color(color);
        data.set_hex(hex(color).into());
        popup::revalidate(&app);
    }));
}

fn tag(app: &App, id: i64) -> Option<Rc<TagDto>> {
    app.store().tags()?.into_iter().find(|tag| tag.id == id)
}

fn edit(app: &Rc<App>, tag: &TagDto) {
    let id = tag.id;
    let form = TagForm {
        name: tag.name.clone(),
        color_argb: tag.color_argb,
        age_rating_id: tag.age_rating_id,
    };
    let popup = Popup::checked(
        PopupKind::Tag,
        form,
        move |form| update_of(id, form),
        move |api, tag| async move { api.update_tag(id, &tag).await },
    );
    let popup = popup::open(app, popup);
    popup::offer_age_ratings(app, &popup, false);
}

/// The fields of a tag.
struct TagForm {
    name: String,
    color_argb: i32,
    /// Kept as it is when it cannot be chosen.
    age_rating_id: Option<i64>,
}

impl Form for TagForm {
    type Value = TagForm;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        let color = Color::from_argb_encoded(self.color_argb.cast_unsigned());
        data.set_name(self.name.as_str().into());
        data.set_color(color);
        data.set_hex(hex(color).into());
        popup::fill_age_rating(app, self.age_rating_id);
    }

    fn read(&self, app: &Rc<App>) -> Option<TagForm> {
        let window = app.window();
        let data = window.global::<PopupData>();
        // A color typed halfway is not saved.
        parse_color(&data.get_hex(), 0xff)?;
        Some(TagForm {
            name: popup::trimmed(data.get_name()),
            color_argb: data.get_color().as_argb_encoded().cast_signed(),
            age_rating_id: popup::age_rating(app),
        })
    }
}

fn tag_of(form: TagForm) -> Option<TagCreateDto> {
    let TagForm { name, color_argb, .. } = form;
    Some(TagCreateDto { name, color_argb }).filter(TagCreateDto::is_valid)
}

fn update_of(id: i64, form: TagForm) -> Option<TagUpdateDto> {
    let TagForm {
        name,
        color_argb,
        age_rating_id,
    } = form;
    let tag = TagUpdateDto {
        id,
        name,
        color_argb,
        age_rating_id,
    };
    Some(tag).filter(TagUpdateDto::is_valid)
}

/// `#RRGGBB`, the `#` being optional.
fn parse_color(text: &str, alpha: u8) -> Option<Color> {
    let digits = text.trim();
    let digits = digits.strip_prefix('#').unwrap_or(digits);
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = u32::from_str_radix(digits, 16).ok()?;
    Some(Color::from_argb_encoded(u32::from(alpha) << 24 | rgb))
}

fn hex(color: Color) -> String {
    format!("#{:02X}{:02X}{:02X}", color.red(), color.green(), color.blue())
}

/// Binds the page to the tags view and loads what is missing.
pub fn opened(app: &Rc<App>, page: &Rc<TagsPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        let window = app.window();
        let data = window.global::<TagsData>();
        data.set_rows(ModelRc::from(state.rows.clone()));
        data.set_search(state.search.as_str().into());
        state.scroll
    };
    view::open(app, page);
    app.window().global::<TagsData>().set_content_y(scroll);
}

pub fn closed(app: &Rc<App>, page: &Rc<TagsPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.scroll = app.window().global::<TagsData>().get_content_y();
}

fn load(app: &Rc<App>) {
    app.store().ensure_catalogs(app);
    app.store().ensure_features(app);
    app.store().ensure_series(app);
    app.store().ensure_age_ratings(app);
}

fn render(app: &Rc<App>, page: &Rc<TagsPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<TagsData>();
    data.set_can_write(store.can(Permission::WriteTags));
    data.set_can_delete(store.can(Permission::DeleteTags));

    let counts = store.series().map(|series| {
        let mut counts = HashMap::<i64, usize>::new();
        for id in series.iter().flat_map(|serie| &serie.tag_ids) {
            *counts.entry(*id).or_default() += 1;
        }
        counts
    });
    let ratings = match store.age_ratings() {
        Stage::Ready(ratings) => Some(ratings),
        _ => None,
    };
    let rating = |id: Option<i64>| {
        let found = ratings
            .iter()
            .flat_map(|ratings| ratings.iter())
            .find(|rating| Some(rating.id) == id);
        found.map(|rating| rating.name.as_str().into()).unwrap_or_default()
    };

    let state = page.state.borrow();
    data.set_sort(state.sort as i32);
    let search = state.search.trim().to_lowercase();
    let mut total = 0;
    let status = store.tag_stage().status(|mut tags| {
        total = tags.len();
        tags.retain(|tag| collate::contains(&tag.name, &search));
        let count = |id: i64| counts.as_ref().map(|counts| counts.get(&id).copied().unwrap_or(0));
        tags.sort_by(|a, b| {
            let most = match state.sort {
                Sort::Name => Ordering::Equal,
                Sort::Series => count(b.id).cmp(&count(a.id)),
            };
            most.then_with(|| collate::compare(&a.name, &b.name))
                .then(a.id.cmp(&b.id))
        });
        let rows = tags
            .iter()
            .map(|tag| TagRow {
                id: to_ui(tag.id),
                name: tag.name.as_str().into(),
                color: Color::from_argb_encoded(tag.color_argb.cast_unsigned()),
                series_count: count(tag.id).map_or(-1, to_ui),
                age_rating: rating(tag.age_rating_id),
            })
            .collect();
        patch(&state.rows, rows, |row| row.id);
        match (total, tags.len()) {
            (0, _) => "NoTags",
            (_, 0) => "NoMatchingTags",
            _ => "",
        }
    });
    data.set_count(to_ui(total));
    data.set_status(status.into());
}

impl View for TagsPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, _page: &Rc<Self>) {
        load(app);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::Catalog(Domain::Tags)
                | Change::CatalogFailed(Domain::Tags, _)
                | Change::AgeRatings
                | Change::SeriesLoaded
                | Change::Serie(_)
                | Change::SerieRemoved(_)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render(app, page);
    }
}

#[cfg(test)]
mod tests {
    use super::{TagForm, hex, parse_color, tag_of, update_of};
    use crate::store::{Change, Domain};
    use crate::view::View;

    #[test]
    fn a_color_is_six_hex_digits_keeping_the_alpha() {
        let color = parse_color(" #12aBef ", 0x80).unwrap();
        assert_eq!(color.as_argb_encoded(), 0x8012_abef);
        assert_eq!(hex(color), "#12ABEF");
        assert!(parse_color("12abef", 0xff).is_some());
        for text in ["", "#12abe", "#12abef0", "#12abeg", "+12abe"] {
            assert!(parse_color(text, 0xff).is_none(), "{text}");
        }
    }

    #[test]
    fn a_tag_needs_a_name() {
        let form = |name: &str| TagForm {
            name: name.into(),
            color_argb: 0,
            age_rating_id: None,
        };
        assert!(tag_of(form("Action")).is_some());
        assert!(tag_of(form("  ")).is_none());
        assert!(update_of(1, form("Action")).is_some());
        assert!(update_of(1, form("  ")).is_none());
    }

    #[test]
    fn the_page_shows_its_tags_and_their_series() {
        let page = super::TagsPage {
            state: Default::default(),
        };
        assert!(page.shows(&Change::Catalog(Domain::Tags)));
        assert!(page.shows(&Change::CatalogFailed(Domain::Tags, String::new())));
        assert!(!page.shows(&Change::Catalog(Domain::Ranks)));
        assert!(page.shows(&Change::SeriesLoaded));
        assert!(page.shows(&Change::AgeRatings));
    }
}
