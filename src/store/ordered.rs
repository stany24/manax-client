//! A whole list of the server, kept in the order it is shown in everywhere: no page sorts it again.

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::HashMap;
use std::rc::Rc;

use manax_library::dto::library::LibraryDto;
use manax_library::dto::person::PersonDto;
use manax_library::dto::person_role::PersonRoleDto;
use manax_library::dto::rank::RankDto;
use manax_library::dto::serie::SerieDto;
use manax_library::dto::tag::TagDto;
use manax_library::dto::user::UserDto;

use crate::collate;

/// What the store keeps in an order: by its key, then by its id.
pub trait Entry {
    type Key<'a>: Ord
    where
        Self: 'a;

    fn id(&self) -> i64;
    fn key(&self) -> Self::Key<'_>;
}

/// A name, in the order of [`collate::compare`].
pub struct Name<'a>(Cow<'a, str>);

impl Ord for Name<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        collate::compare(&self.0, &other.0)
    }
}

impl PartialOrd for Name<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Name<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Name<'_> {}

macro_rules! by_name {
    ($($dto:ty: $name:expr;)*) => {$(
        impl Entry for $dto {
            type Key<'a> = Name<'a>;

            fn id(&self) -> i64 {
                self.id
            }

            fn key(&self) -> Name<'_> {
                let name: fn(&Self) -> Cow<'_, str> = $name;
                Name(name(self))
            }
        }
    )*};
}

by_name! {
    SerieDto: |serie| serie.title.as_str().into();
    LibraryDto: |library| library.name.as_str().into();
    TagDto: |tag| tag.name.as_str().into();
    PersonDto: |person| full_name(person).into();
    PersonRoleDto: |role| role.name.as_str().into();
    UserDto: |user| user.username.as_str().into();
}

/// From the best.
impl Entry for RankDto {
    type Key<'a> = Reverse<i32>;

    fn id(&self) -> i64 {
        self.id
    }

    fn key(&self) -> Reverse<i32> {
        Reverse(self.value)
    }
}

/// The name a person is shown and ordered by.
pub fn full_name(person: &PersonDto) -> String {
    let (first, last, pseudonym) = (&person.first_name, &person.last_name, &person.pseudonym);
    if pseudonym.trim().is_empty() {
        format!("{first} {last}").trim().to_owned()
    } else if first.trim().is_empty() && last.trim().is_empty() {
        pseudonym.clone()
    } else {
        format!("{first} '{pseudonym}' {last}").trim().to_owned()
    }
}

/// The entries in their order, each also found by its id.
pub struct Ordered<T> {
    entries: Vec<Rc<T>>,
    by_id: HashMap<i64, Rc<T>>,
}

impl<T> Default for Ordered<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            by_id: HashMap::new(),
        }
    }
}

impl<T: Entry> FromIterator<T> for Ordered<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        let by_id: HashMap<i64, Rc<T>> = items.into_iter().map(|item| (item.id(), Rc::new(item))).collect();
        // Each key is made once: the one of a person is a new text.
        let mut keyed: Vec<_> = by_id.values().map(|item| ((item.key(), item.id()), item)).collect();
        keyed.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        let entries = keyed.into_iter().map(|(_, item)| item.clone()).collect();
        Self { entries, by_id }
    }
}

impl<T: Entry> Ordered<T> {
    /// Adds the item, in place of the one of the same id.
    pub fn insert(&mut self, item: Rc<T>) {
        self.remove(item.id());
        let (Ok(place) | Err(place)) = self.place(&item);
        self.by_id.insert(item.id(), item.clone());
        self.entries.insert(place, item);
    }

    pub fn remove(&mut self, id: i64) {
        let Some(item) = self.by_id.remove(&id) else { return };
        if let Ok(place) = self.place(&item) {
            self.entries.remove(place);
        }
    }

    pub fn get(&self, id: i64) -> Option<&Rc<T>> {
        self.by_id.get(&id)
    }

    pub fn to_vec(&self) -> Vec<Rc<T>> {
        self.entries.clone()
    }

    /// Where the item is, or is to be added.
    fn place(&self, item: &T) -> Result<usize, usize> {
        let wanted = (item.key(), item.id());
        self.entries
            .binary_search_by(|entry| (entry.key(), entry.id()).cmp(&wanted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(id: i64, name: &str) -> LibraryDto {
        LibraryDto {
            id,
            name: name.into(),
            creation: Default::default(),
            age_rating_id: None,
        }
    }

    fn ids<T: Entry>(ordered: &Ordered<T>) -> Vec<i64> {
        assert_eq!(ordered.entries.len(), ordered.by_id.len());
        ordered.entries.iter().map(|entry| entry.id()).collect()
    }

    #[test]
    fn names_follow_the_collation_then_the_id() {
        let libraries = [
            library(4, "Zorro"),
            library(3, "eden"),
            library(1, "Élan"),
            library(2, "Eden"),
        ];
        assert_eq!(ids(&Ordered::from_iter(libraries)), [2, 3, 1, 4]);
    }

    #[test]
    fn an_entry_renamed_moves_and_one_gone_leaves() {
        let mut libraries = Ordered::from_iter([library(1, "A"), library(2, "B"), library(3, "C")]);
        libraries.insert(Rc::new(library(1, "D")));
        assert_eq!(ids(&libraries), [2, 3, 1]);
        libraries.insert(Rc::new(library(4, "b")));
        assert_eq!(ids(&libraries), [2, 4, 3, 1]);
        assert_eq!(libraries.get(1).unwrap().name, "D");
        libraries.remove(2);
        libraries.remove(2);
        assert_eq!(ids(&libraries), [4, 3, 1]);
        assert!(libraries.get(2).is_none());
    }

    #[test]
    fn ranks_come_from_the_best() {
        let rank = |id, value| RankDto {
            id,
            value,
            name: String::new(),
        };
        let mut ranks = Ordered::from_iter([rank(1, 10), rank(3, 90), rank(2, 90)]);
        assert_eq!(ids(&ranks), [2, 3, 1]);
        ranks.insert(Rc::new(rank(1, 95)));
        assert_eq!(ids(&ranks), [1, 2, 3]);
    }

    #[test]
    fn persons_are_ordered_by_the_name_shown() {
        let person = |id, first: &str, last: &str, pseudonym: &str| PersonDto {
            id,
            first_name: first.into(),
            last_name: last.into(),
            pseudonym: pseudonym.into(),
            description: String::new(),
            serie_ids: Vec::new(),
            series: Vec::new(),
        };
        let persons = [
            person(1, "Zoe", "Abel", ""),
            person(2, "", "", "Mori"),
            person(3, "Ann", "Zed", "Kay"),
        ];
        assert_eq!(ids(&Ordered::from_iter(persons)), [3, 2, 1]);
    }
}
