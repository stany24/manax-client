//! The filter and order of a library tab, applied to the cached series.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::rc::Rc;

use manax_library::dto::serie::{SerieDto, Status};

use crate::collate;

/// A filter button cycles through these.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    #[default]
    Off,
    Included,
    Excluded,
}

impl Choice {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Included,
            Self::Included => Self::Excluded,
            Self::Excluded => Self::Off,
        }
    }
}

/// The numbers are the ones of the sort buttons, in `ui/filter.slint`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    #[default]
    Name = 0,
    Random = 1,
    UpdateTime = 2,
    CreateTime = 3,
    ChapterCount = 4,
}

impl SortMode {
    pub fn from_index(index: i32) -> Option<Self> {
        [
            Self::Name,
            Self::Random,
            Self::UpdateTime,
            Self::CreateTime,
            Self::ChapterCount,
        ]
        .into_iter()
        .find(|&mode| mode as i32 == index)
    }
}

/// A random order, the same as long as it is kept.
#[derive(Default, Clone)]
struct Shuffle(RandomState);

impl PartialEq for Shuffle {
    fn eq(&self, other: &Self) -> bool {
        self.0.hash_one(0) == other.0.hash_one(0)
    }
}

#[derive(Default, Clone, PartialEq)]
pub struct Filter {
    /// Found in the title or an alternative title.
    pub search: String,
    /// By `Status` number.
    pub statuses: [Choice; 4],
    /// By tag; the missing ones are off.
    pub tags: HashMap<i64, Choice>,
    pub match_all_tags: bool,
    /// A serie passes with any of them.
    pub persons: HashSet<i64>,
    pub sort: SortMode,
    pub descending: bool,
    random: Shuffle,
}

impl Filter {
    /// Choosing the current order again reverses it.
    pub fn sort_by(&mut self, mode: SortMode) {
        if self.sort == mode {
            self.descending = !self.descending;
        } else {
            self.sort = mode;
        }
    }

    pub fn cycle_status(&mut self, index: usize) {
        if let Some(choice) = self.statuses.get_mut(index) {
            *choice = choice.next();
        }
    }

    pub fn tag(&self, id: i64) -> Choice {
        self.tags.get(&id).copied().unwrap_or_default()
    }

    pub fn cycle_tag(&mut self, id: i64) {
        match self.tag(id).next() {
            Choice::Off => self.tags.remove(&id),
            next => self.tags.insert(id, next),
        };
    }

    /// Turns off what narrows the series down: the search, statuses, tags and persons. The order stays.
    pub fn clear(&mut self) {
        self.search.clear();
        self.statuses = Default::default();
        self.tags.clear();
        self.persons.clear();
    }

    /// The series passing the filter, in its order.
    pub fn apply(&self, mut series: Vec<Rc<SerieDto>>) -> Vec<Rc<SerieDto>> {
        let search = self.search.trim().to_lowercase();
        series.retain(|serie| self.matches(serie, &search));
        series.sort_by(|a, b| self.compare(a, b));
        series
    }

    fn matches(&self, serie: &SerieDto, search: &str) -> bool {
        if !search.is_empty()
            && !collate::contains(&serie.title, search)
            && !serie
                .alternative_titles
                .iter()
                .any(|title| collate::contains(&title.name, search))
        {
            return false;
        }
        let status = self.statuses[status_index(serie.status)];
        if status == Choice::Excluded || (status == Choice::Off && self.statuses.contains(&Choice::Included)) {
            return false;
        }
        let has = |id: &i64| serie.tag_ids.contains(id);
        let mut included = self
            .tags
            .iter()
            .filter(|(_, choice)| **choice == Choice::Included)
            .map(|(id, _)| id)
            .peekable();
        if included.peek().is_some() {
            let passes = if self.match_all_tags {
                included.all(has)
            } else {
                included.any(has)
            };
            if !passes {
                return false;
            }
        }
        if serie.tag_ids.iter().any(|&id| self.tag(id) == Choice::Excluded) {
            return false;
        }
        self.persons.is_empty()
            || serie
                .persons
                .iter()
                .any(|person| self.persons.contains(&person.person_id))
    }

    fn compare(&self, a: &SerieDto, b: &SerieDto) -> Ordering {
        let title = || collate::compare(&a.title, &b.title).then(a.id.cmp(&b.id));
        let directed = |order: Ordering| if self.descending { order.reverse() } else { order };
        match self.sort {
            SortMode::Name => directed(title()),
            SortMode::Random => directed(self.random.0.hash_one(a.id).cmp(&self.random.0.hash_one(b.id))),
            SortMode::UpdateTime => directed(a.last_modification.cmp(&b.last_modification)).then_with(title),
            SortMode::CreateTime => directed(a.creation.cmp(&b.creation)).then_with(title),
            // Many series share a count: the title keeps their order stable.
            SortMode::ChapterCount => directed(a.chapter_count.cmp(&b.chapter_count)).then_with(title),
        }
    }
}

fn status_index(status: Status) -> usize {
    status as usize
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use manax_library::dto::serie::SerieDto;
    use serde_json::json;

    use super::{Choice, Filter, SortMode};

    fn serie(id: i64, title: &str, status: i32, tags: &[i64], persons: &[i64], chapters: i32) -> Rc<SerieDto> {
        let persons: Vec<_> = persons
            .iter()
            .map(|person| json!({"personId": person, "personRoleId": 1}))
            .collect();
        Rc::new(
            serde_json::from_value(json!({
                "id": id, "persons": persons, "tagIds": tags, "libraryId": 1, "title": title, "description": "hidden",
                "status": status, "creation": format!("2026-01-0{id}T00:00:00Z"),
                "lastModification": format!("2026-02-0{}T00:00:00Z", 9 - id), "ageRatingId": null,
                "isAgeRatingManual": false, "alternativeTitles": [{"id": 1, "name": format!("alt{id}"), "language": ""}],
                "relations": [], "similarSerieIds": [], "chapterCount": chapters
            }))
            .unwrap(),
        )
    }

    #[test]
    fn clearing_turns_every_filter_off_but_the_order() {
        let mut filter = Filter {
            search: "salt".into(),
            persons: [1].into(),
            ..Filter::default()
        };
        filter.cycle_status(0);
        filter.cycle_tag(3);
        filter.sort_by(SortMode::ChapterCount);
        filter.clear();
        assert!(filter.search.is_empty());
        assert_eq!(filter.statuses, [Choice::Off; 4]);
        assert_eq!(filter.tag(3), Choice::Off);
        assert!(filter.persons.is_empty());
        assert!(filter.sort == SortMode::ChapterCount, "the order stays");
    }

    fn all() -> Vec<Rc<SerieDto>> {
        vec![
            serie(1, "Beta", 0, &[10, 11], &[5], 3),
            serie(2, "alpha", 1, &[10], &[6], 3),
            serie(3, "Gamma", 2, &[], &[], 1),
        ]
    }

    fn ids(filter: &Filter) -> Vec<i64> {
        filter.apply(all()).iter().map(|serie| serie.id).collect()
    }

    #[test]
    fn no_filter_keeps_everything_by_name() {
        assert_eq!(ids(&Filter::default()), [2, 1, 3]);
    }

    #[test]
    fn search_reads_titles_and_alternative_titles_only() {
        let mut filter = Filter {
            search: " BET ".into(),
            ..Filter::default()
        };
        assert_eq!(ids(&filter), [1]);
        filter.search = "alt3".into();
        assert_eq!(ids(&filter), [3]);
        filter.search = "hidden".into();
        assert!(ids(&filter).is_empty());
    }

    #[test]
    fn statuses_include_and_exclude() {
        let mut filter = Filter::default();
        filter.cycle_status(0);
        filter.cycle_status(1);
        assert_eq!(ids(&filter), [2, 1]);
        filter.cycle_status(1);
        assert_eq!(ids(&filter), [1]);
        filter.cycle_status(0);
        assert_eq!(filter.statuses[0], Choice::Excluded);
        assert_eq!(ids(&filter), [3]);
    }

    #[test]
    fn tags_match_any_or_all_and_exclude() {
        let mut filter = Filter::default();
        filter.cycle_tag(10);
        filter.cycle_tag(11);
        assert_eq!(ids(&filter), [2, 1]);
        filter.match_all_tags = true;
        assert_eq!(ids(&filter), [1]);
        filter.cycle_tag(11);
        assert_eq!(ids(&filter), [2]);
    }

    #[test]
    fn any_selected_person_passes() {
        let mut filter = Filter::default();
        filter.persons.extend([5, 6]);
        assert_eq!(ids(&filter), [2, 1]);
    }

    #[test]
    fn each_order_can_be_reversed() {
        let mut filter = Filter::default();
        filter.sort_by(SortMode::Name);
        assert_eq!(ids(&filter), [3, 1, 2]);
        filter.sort_by(SortMode::CreateTime);
        assert_eq!(ids(&filter), [3, 2, 1], "the direction is kept");
        filter.sort_by(SortMode::CreateTime);
        assert_eq!(ids(&filter), [1, 2, 3]);
        filter.sort_by(SortMode::UpdateTime);
        assert_eq!(ids(&filter), [3, 2, 1]);
        filter.sort_by(SortMode::ChapterCount);
        assert_eq!(ids(&filter), [3, 2, 1], "ties by title");
    }

    #[test]
    fn the_random_order_stays() {
        let mut filter = Filter::default();
        filter.sort_by(SortMode::Random);
        let order = ids(&filter);
        assert_eq!(ids(&filter), order);
        filter.sort_by(SortMode::Random);
        assert_eq!(ids(&filter), order.into_iter().rev().collect::<Vec<_>>());
    }
}
