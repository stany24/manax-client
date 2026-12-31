//! The maximum age rating the user picked for the home page on this device (`Appearance::home_max_age_rating`). It
//! only narrows that page; what the user may see stays the server's to say. The settings page offers it, to a user who
//! may read the age ratings: for others, or with their feature off, a maximum kept does nothing.

use std::collections::HashSet;
use std::rc::Rc;

use manax_library::dto::age_rating::AgeRatingDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieDto;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::app::{App, bind};
use crate::navigation::Page;
use crate::store::{Change, Domain, Stage};
use crate::ui_int::{to_ui, ui_index};
use crate::{AppWindow, BrowseData};

/// The series the home page shows. The tabs of the libraries show them all.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HomeLimit {
    /// The ids of the age ratings within the maximum; `None` without one.
    within: Option<HashSet<i64>>,
}

impl HomeLimit {
    /// Until the age ratings are loaded, a maximum leaves out every rated serie.
    pub fn of(app: &App) -> Self {
        match app.store().age_ratings() {
            Stage::Ready(ratings) => Self::new(maximum(app), &ratings),
            _ => Self::new(maximum(app), &[]),
        }
    }

    fn new(maximum: Option<i32>, ratings: &[AgeRatingDto]) -> Self {
        let within = |max| {
            let within = ratings.iter().filter(|rating| rating.value <= max);
            within.map(|rating| rating.id).collect()
        };
        Self {
            within: maximum.map(within),
        }
    }

    /// Unrated series are always shown.
    pub fn shows(&self, serie: &SerieDto) -> bool {
        match (&self.within, serie.age_rating_id) {
            (Some(within), Some(rating)) => within.contains(&rating),
            _ => true,
        }
    }
}

/// The maximum in use, as the value of an age rating.
pub fn maximum(app: &App) -> Option<i32> {
    in_use(
        app.local.appearance.read(|appearance| appearance.home_max_age_rating),
        app.store().allows(Permission::ReadAgeRatings),
    )
}

fn in_use(kept: Option<i32>, may_read_ratings: bool) -> Option<i32> {
    kept.filter(|_| may_read_ratings)
}

/// Whether `change` may alter which series the home page shows.
fn altered_by(change: &Change) -> bool {
    matches!(
        change,
        Change::HomeLimit | Change::AgeRatings | Change::Features | Change::Permissions
    )
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    window
        .global::<BrowseData>()
        .on_max_age_rating_chosen(bind!(app, |app, index| {
            let Some(choices) = offered(&app) else { return };
            let Some((maximum, _)) = ui_index(index).and_then(|index| choices.rows.get(index)) else {
                return;
            };
            app.local
                .appearance
                .change(|appearance| appearance.home_max_age_rating = *maximum);
            app.store().home_limit_chosen(&app);
        }));
}

/// The settings page opened.
pub fn opened(app: &Rc<App>) {
    app.store().ensure_age_ratings(app);
    show(app);
}

/// Told of every change of the session.
pub fn changed(app: &Rc<App>, _: &Rc<App>, change: &Change) {
    let shown = altered_by(change) || matches!(change, Change::Resync | Change::Catalog(Domain::Users));
    if shown && matches!(app.current_page(), Some(Page::Settings)) {
        opened(app);
    }
}

fn show(app: &App) {
    let window = app.window();
    let data = window.global::<BrowseData>();
    let choices = offered(app);
    data.set_show_max_age_rating(choices.is_some());
    let Some(choices) = choices else { return };
    let names: Vec<SharedString> = choices.rows.iter().map(|(_, name)| name.as_str().into()).collect();
    data.set_max_age_ratings(ModelRc::from(Rc::new(VecModel::from(names))));
    data.set_max_age_rating(to_ui(choices.chosen));
}

/// What the dropdown offers; `None` when there is nothing to pick, or not yet.
fn offered(app: &App) -> Option<Choices> {
    if !app.store().allows(Permission::ReadAgeRatings) {
        return None;
    }
    let Stage::Ready(ratings) = app.store().age_ratings() else {
        return None;
    };
    Some(Choices::new(&ratings, app.age_rating(), maximum(app)))
}

/// The rows of the dropdown, each with the maximum it stands for and its name.
#[derive(Debug, PartialEq, Eq)]
struct Choices {
    /// First no limit, which the view names.
    rows: Vec<(Option<i32>, String)>,
    chosen: usize,
}

impl Choices {
    /// The ratings, lowest first, up to the user's `own`. Chosen is the highest one within the maximum, which shows the
    /// same series; a maximum below them all, its rating deleted, is offered as its value.
    fn new(ratings: &[AgeRatingDto], own: Option<i64>, maximum: Option<i32>) -> Self {
        let limit = ratings.iter().find(|rating| Some(rating.id) == own);
        let limit = limit.map_or(i32::MAX, |rating| rating.value);
        let mut rows = vec![(None, String::new())];
        let offered = ratings.iter().filter(|rating| rating.value <= limit);
        rows.extend(offered.map(|rating| (Some(rating.value), rating.name.clone())));
        let Some(maximum) = maximum else {
            return Self { rows, chosen: 0 };
        };
        let within = |(value, _): &(Option<i32>, String)| value.is_some_and(|value| value <= maximum);
        let chosen = rows.iter().rposition(within).unwrap_or_else(|| {
            rows.insert(1, (Some(maximum), maximum.to_string()));
            1
        });
        Self { rows, chosen }
    }
}

#[cfg(test)]
mod tests {
    use manax_library::dto::age_rating::AgeRatingDto;
    use manax_library::dto::serie::SerieDto;
    use serde_json::json;

    use super::{Choices, HomeLimit, in_use};

    fn ratings() -> Vec<AgeRatingDto> {
        let rating = |id, name: &str, value| AgeRatingDto {
            id,
            name: name.into(),
            value,
        };
        vec![rating(3, "Everyone", 0), rating(1, "Teen", 12), rating(2, "Adult", 18)]
    }

    fn rated(rating: Option<i64>) -> SerieDto {
        serde_json::from_value(json!({
            "id": 1, "title": "Serie", "description": "", "status": 0, "ageRatingId": rating,
            "isAgeRatingManual": false, "libraryId": 1, "persons": [], "tagIds": [], "alternativeTitles": [],
            "relations": [], "similarSerieIds": [], "chapterCount": 0,
            "creation": "2026-01-01T00:00:00Z", "lastModification": "2026-01-01T00:00:00Z",
        }))
        .unwrap()
    }

    /// The home page of a user with this maximum.
    fn up_to(maximum: i32) -> HomeLimit {
        HomeLimit::new(Some(maximum), &ratings())
    }

    #[test]
    fn series_above_the_maximum_are_left_out_and_unrated_ones_stay() {
        let limit = up_to(12);
        let shown = [None, Some(3), Some(1), Some(2)].map(|rating| limit.shows(&rated(rating)));
        // Unrated, below, at, above.
        assert_eq!(shown, [true, true, true, false]);
        assert!(HomeLimit::new(None, &ratings()).shows(&rated(Some(2))));
    }

    #[test]
    fn a_serie_of_a_rating_not_known_yet_is_left_out() {
        let limit = HomeLimit::new(Some(18), &[]);
        assert!(!limit.shows(&rated(Some(1))));
        assert!(limit.shows(&rated(None)));
    }

    #[test]
    fn a_maximum_does_nothing_without_access_to_the_ratings() {
        assert_eq!(in_use(Some(12), true), Some(12));
        assert_eq!(in_use(Some(12), false), None);
        assert_eq!(in_use(None, true), None);
    }

    fn names(choices: &Choices) -> Vec<&str> {
        choices.rows.iter().map(|(_, name)| name.as_str()).collect()
    }

    #[test]
    fn the_ratings_are_offered_up_to_the_users_own() {
        let choices = Choices::new(&ratings(), Some(1), None);
        assert_eq!((names(&choices), choices.chosen), (vec!["", "Everyone", "Teen"], 0));
        let choices = Choices::new(&ratings(), Some(2), Some(12));
        assert_eq!(names(&choices), ["", "Everyone", "Teen", "Adult"]);
        assert_eq!(choices.rows[choices.chosen].0, Some(12));
    }

    #[test]
    fn a_maximum_outlives_its_rating() {
        // The highest one left within it shows the same series.
        let choices = Choices::new(&ratings(), Some(2), Some(16));
        assert_eq!(names(&choices)[choices.chosen], "Teen");
        let choices = Choices::new(&ratings()[1..], Some(2), Some(6));
        assert_eq!((names(&choices), choices.chosen), (vec!["", "6", "Teen", "Adult"], 1));
    }
}
