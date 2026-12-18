//! The ranks page: every rank by its level, highest first, created, edited and deleted from
//! there. Deleting offers to move the series ranked this way to the neighbouring rank, only where there is one. The
//! rank of the user on a serie page is picked with [`choose`].

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use manax_library::dto::permission::Permission;
use manax_library::dto::rank::{RankCreateDto, RankDeletionAction, RankDto, RankUpdateDto, UserRankCreateDto};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::{App, bind};
use crate::models::patch;
use crate::popup::{self, Form, Popup};
use crate::store::{Change, Domain};
use crate::ui_int::to_ui;
use crate::view::{self, View};
use crate::{AppWindow, PopupData, PopupKind, RankRow, RanksData, notices};

/// The level of a new rank.
const NEW_LEVEL: i32 = 10;

pub struct RanksPage {
    state: RefCell<RanksState>,
}

#[derive(Default)]
struct RanksState {
    shown: bool,
    /// The list's `content-y`, saved when the page closes.
    scroll: f32,
    rows: Rc<VecModel<RankRow>>,
}

impl RanksPage {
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
    let data = window.global::<RanksData>();

    data.on_create(bind!(app, |app, name| {
        let popup = Popup::checked(
            PopupKind::Rank,
            |form| rank_of(form).is_some_and(|rank| rank.is_valid()),
            // Only confirmed with a rank.
            |api, form| async move { api.create_rank(&rank_of(&form).unwrap_or_default()).await.map(drop) },
        );
        let form = Form {
            name: name.into(),
            value: NEW_LEVEL.to_string(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_edit(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(rank) = rank(&app, id) else { return };
        let popup = Popup::checked(
            PopupKind::Rank,
            |form| update_of(form).is_some_and(|rank| rank.is_valid()),
            move |api, form| async move { api.update_rank(id, &update_of(&form).unwrap_or_default()).await },
        );
        let form = Form {
            name: rank.name.clone(),
            value: rank.value.to_string(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
    }));

    data.on_delete(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(rank) = rank(&app, id) else { return };
        let ranks = app.store().ranks().unwrap_or_default();
        let (above, below) = neighbours(&ranks, &rank);
        let popup = Popup::new(PopupKind::DeleteRank, move |api, form| async move {
            let action = match form.problem {
                Some(0) => RankDeletionAction::MoveAbove,
                Some(1) => RankDeletionAction::MoveBelow,
                _ => RankDeletionAction::Remove,
            };
            api.delete_rank(id, action).await
        });
        let form = Form {
            name: rank.name.clone(),
            ..Form::default()
        };
        popup::open(&app, popup, form);
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_move_above(above.map(|rank| rank.name.as_str()).unwrap_or_default().into());
        data.set_move_below(below.map(|rank| rank.name.as_str()).unwrap_or_default().into());
    }));
}

/// None without a number for the level.
fn rank_of(form: &Form) -> Option<RankCreateDto> {
    Some(RankCreateDto {
        value: form.value.parse().ok()?,
        name: form.name.clone(),
    })
}

/// None without a number for the level.
fn update_of(form: &Form) -> Option<RankUpdateDto> {
    Some(RankUpdateDto {
        value: form.value.parse().ok()?,
        name: form.name.clone(),
    })
}

fn rank(app: &App, id: i64) -> Option<Rc<RankDto>> {
    app.store().ranks()?.into_iter().find(|rank| rank.id == id)
}

/// The ranks just above and just below by level, the ones a deletion can move the series to: the server picks the same
/// from the levels.
fn neighbours<'a>(ranks: &'a [Rc<RankDto>], rank: &RankDto) -> (Option<&'a RankDto>, Option<&'a RankDto>) {
    let others = ranks.iter().map(|other| &**other).filter(|other| other.id != rank.id);
    let above = others
        .clone()
        .filter(|other| other.value > rank.value)
        .min_by_key(|other| other.value);
    let below = others
        .filter(|other| other.value < rank.value)
        .max_by_key(|other| other.value);
    (above, below)
}

/// Lets the user pick the rank of a serie: the ranks from the best, the current one chosen.
pub fn choose(app: &Rc<App>, serie_id: i64) {
    let Some(mut ranks) = app.store().ranks() else { return };
    let current = app.store().my_rank(serie_id);
    ranks.sort_by(|a, b| b.value.cmp(&a.value).then(a.id.cmp(&b.id)));
    let ids: Vec<i64> = ranks.iter().map(|rank| rank.id).collect();
    // What the confirmed call picked, for the store once the server took it.
    let picked = Rc::new(Cell::new(None));
    let popup = Popup::new(PopupKind::ChooseRank, {
        let ids = ids.clone();
        let picked = picked.clone();
        move |api, form| {
            let rank_id = form.problem.and_then(|index| ids.get(index).copied());
            picked.set(rank_id);
            async move {
                match rank_id {
                    Some(rank_id) => api.set_my_rank(&UserRankCreateDto { serie_id, rank_id }).await,
                    None => Ok(()),
                }
            }
        }
    })
    .then(move |app| {
        if let Some(rank_id) = picked.get() {
            app.store().rank_given(app, serie_id, Some(rank_id));
        }
        notices::show(app, "RankSet");
    });
    let form = Form {
        problem: current.and_then(|id| ids.iter().position(|rank| *rank == id)),
        ..Form::default()
    };
    popup::open(app, popup, form);
    let names: Vec<slint::SharedString> = ranks.iter().map(|rank| rank.name.as_str().into()).collect();
    let window = app.window();
    let data = window.global::<PopupData>();
    data.set_problems(ModelRc::from(Rc::new(VecModel::from(names))));
    data.set_problem(
        current
            .and_then(|id| ids.iter().position(|rank| *rank == id))
            .map_or(-1, to_ui),
    );
    popup::revalidate(app);
}

/// Binds the page to the ranks view and loads what is missing.
pub fn opened(app: &Rc<App>, page: &Rc<RanksPage>) {
    let scroll = {
        let mut state = page.state.borrow_mut();
        state.shown = true;
        app.window()
            .global::<RanksData>()
            .set_rows(ModelRc::from(state.rows.clone()));
        state.scroll
    };
    view::open(app, page);
    app.window().global::<RanksData>().set_content_y(scroll);
}

pub fn closed(app: &Rc<App>, page: &Rc<RanksPage>) {
    let mut state = page.state.borrow_mut();
    state.shown = false;
    state.scroll = app.window().global::<RanksData>().get_content_y();
}

fn load(app: &Rc<App>) {
    app.store().ensure_ranks(app);
}

fn render(app: &Rc<App>, page: &Rc<RanksPage>) {
    if !page.state.borrow().shown {
        return;
    }
    let store = app.store();
    let window = app.window();
    let data = window.global::<RanksData>();
    data.set_can_write(store.can(Permission::WriteRanks));
    data.set_can_delete(store.can(Permission::DeleteRanks));

    let state = page.state.borrow();
    let status = store.rank_stage().status(|mut ranks| {
        ranks.sort_by(|a, b| b.value.cmp(&a.value).then(a.id.cmp(&b.id)));
        let rows = ranks
            .iter()
            .map(|rank| RankRow {
                id: to_ui(rank.id),
                name: rank.name.as_str().into(),
                value: rank.value,
            })
            .collect();
        patch(&state.rows, rows, |row| row.id);
        if ranks.is_empty() { "NoRanks" } else { "" }
    });
    data.set_status(status.into());
}

impl View for RanksPage {
    fn shown(&self) -> bool {
        self.state.borrow().shown
    }

    fn load(app: &Rc<App>, _page: &Rc<Self>) {
        load(app);
    }

    fn shows(&self, change: &Change) -> bool {
        matches!(
            change,
            Change::Catalog(Domain::Ranks) | Change::CatalogFailed(Domain::Ranks, _)
        )
    }

    fn render(app: &Rc<App>, page: &Rc<Self>) {
        render(app, page);
    }
}

#[cfg(test)]
mod tests {
    use crate::store::{Change, Domain};
    use crate::view::View;
    use std::rc::Rc;

    use manax_library::dto::rank::RankDto;

    use super::{Form, neighbours, rank_of, update_of};

    fn rank(id: i64, value: i32) -> Rc<RankDto> {
        Rc::new(RankDto {
            id,
            value,
            name: format!("rank {id}"),
        })
    }

    #[test]
    fn a_deletion_moves_to_the_ranks_around_it_by_level() {
        let ranks = [rank(1, 10), rank(2, 50), rank(3, 30), rank(4, 90)];
        let (above, below) = neighbours(&ranks, &ranks[2]);
        assert_eq!(above.map(|rank| rank.id), Some(2));
        assert_eq!(below.map(|rank| rank.id), Some(1));
        let (above, below) = neighbours(&ranks, &ranks[3]);
        assert!(above.is_none(), "nothing above the best");
        assert_eq!(below.map(|rank| rank.id), Some(2));
        let (above, below) = neighbours(&ranks[..1], &ranks[0]);
        assert!(above.is_none() && below.is_none());
    }

    #[test]
    fn a_rank_needs_a_name_and_a_number() {
        let form = |name: &str, value: &str| Form {
            name: name.into(),
            value: value.into(),
            ..Form::default()
        };
        assert!(rank_of(&form("Good", "-2")).is_some_and(|rank| rank.is_valid()));
        assert!(rank_of(&form("  ", "1")).is_some_and(|rank| !rank.is_valid()));
        assert!(rank_of(&form("Good", "")).is_none());
        assert!(update_of(&form("Good", "1")).is_some_and(|rank| rank.is_valid()));
        assert!(update_of(&form("  ", "1")).is_some_and(|rank| !rank.is_valid()));
        assert!(update_of(&form("Good", "one")).is_none());
    }

    #[test]
    fn the_page_shows_its_catalog_alone() {
        let page = super::RanksPage {
            state: Default::default(),
        };
        assert!(page.shows(&Change::Catalog(Domain::Ranks)));
        assert!(page.shows(&Change::CatalogFailed(Domain::Ranks, String::new())));
        assert!(!page.shows(&Change::Catalog(Domain::Tags)));
        assert!(!page.shows(&Change::SeriesLoaded));
    }
}
