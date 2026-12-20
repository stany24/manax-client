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
use crate::popup::{self, Form, LevelForm, Popup};
use crate::store::{Change, Domain};
use crate::ui_int::{to_ui, ui_index};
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
        let form = LevelForm {
            name: name.into(),
            value: NEW_LEVEL.to_string(),
        };
        let popup = Popup::checked(PopupKind::Rank, form, rank_of, |api, rank| async move {
            api.create_rank(&rank).await.map(drop)
        });
        popup::open(&app, popup);
    }));

    data.on_edit(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(rank) = rank(&app, id) else { return };
        let form = LevelForm {
            name: rank.name.clone(),
            value: rank.value.to_string(),
        };
        let popup = Popup::checked(PopupKind::Rank, form, update_of, move |api, rank| async move {
            api.update_rank(id, &rank).await
        });
        popup::open(&app, popup);
    }));

    data.on_delete(bind!(app, |app, id| {
        let id = i64::from(id);
        let Some(rank) = rank(&app, id) else { return };
        let ranks = app.store().ranks().unwrap_or_default();
        let (above, below) = neighbours(&ranks, &rank);
        let name = |rank: Option<&RankDto>| rank.map(|rank| rank.name.clone()).unwrap_or_default();
        let form = DeletionForm {
            name: rank.name.clone(),
            above: name(above),
            below: name(below),
        };
        let popup = Popup::new(PopupKind::DeleteRank, form, move |api, action| async move {
            api.delete_rank(id, action).await
        });
        popup::open(&app, popup);
    }));
}

/// What becomes of the series given the rank: the ranks they can move to by name, empty when there is none.
struct DeletionForm {
    name: String,
    above: String,
    below: String,
}

impl Form for DeletionForm {
    type Value = RankDeletionAction;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        data.set_name(self.name.as_str().into());
        data.set_move_above(self.above.as_str().into());
        data.set_move_below(self.below.as_str().into());
        data.set_problem(-1);
    }

    fn read(&self, app: &Rc<App>) -> Option<RankDeletionAction> {
        match app.window().global::<PopupData>().get_problem() {
            0 => Some(RankDeletionAction::MoveAbove),
            1 => Some(RankDeletionAction::MoveBelow),
            2 => Some(RankDeletionAction::Remove),
            _ => None,
        }
    }
}

/// The rank of a serie, picked among these.
struct ChoiceForm {
    ranks: Vec<Rc<RankDto>>,
    current: Option<i64>,
}

impl Form for ChoiceForm {
    type Value = i64;

    fn fill(&self, app: &Rc<App>) {
        let window = app.window();
        let data = window.global::<PopupData>();
        let names: Vec<slint::SharedString> = self.ranks.iter().map(|rank| rank.name.as_str().into()).collect();
        let current = self.ranks.iter().position(|rank| Some(rank.id) == self.current);
        data.set_problems(ModelRc::from(Rc::new(VecModel::from(names))));
        data.set_problem(current.map_or(-1, to_ui));
    }

    fn read(&self, app: &Rc<App>) -> Option<i64> {
        let picked = ui_index(app.window().global::<PopupData>().get_problem())?;
        self.ranks.get(picked).map(|rank| rank.id)
    }
}

fn rank_of((name, value): (String, i32)) -> Option<RankCreateDto> {
    Some(RankCreateDto { value, name }).filter(RankCreateDto::is_valid)
}

fn update_of((name, value): (String, i32)) -> Option<RankUpdateDto> {
    Some(RankUpdateDto { value, name }).filter(RankUpdateDto::is_valid)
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
    // What the confirmed call picked, for the store once the server took it.
    let picked = Rc::new(Cell::new(None));
    let popup = Popup::new(PopupKind::ChooseRank, ChoiceForm { ranks, current }, {
        let picked = picked.clone();
        move |api, rank_id| {
            picked.set(Some(rank_id));
            async move { api.set_my_rank(&UserRankCreateDto { serie_id, rank_id }).await }
        }
    })
    .then(move |app| {
        if let Some(rank_id) = picked.get() {
            app.store().rank_given(app, serie_id, Some(rank_id));
        }
        notices::show(app, "RankSet");
    });
    popup::open(app, popup);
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

    use super::{neighbours, rank_of, update_of};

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
    fn a_rank_needs_a_name() {
        assert!(rank_of(("Good".into(), -2)).is_some());
        assert!(rank_of(("  ".into(), 1)).is_none());
        assert!(update_of(("Good".into(), 1)).is_some());
        assert!(update_of(("  ".into(), 1)).is_none());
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
