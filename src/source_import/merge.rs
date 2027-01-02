//! What an import writes of the fields of a serie: which are empty, and what becomes of those that are not. One rule for
//! every pass over a serie. What the run linked itself does not count as a value the serie had: a serie whose related
//! entries are matched one after the other still gets them all.

use std::collections::HashSet;

use manax_library::dto::serie::{
    AlternativeTitleDto, SerieDto, SeriePersonDto, SerieRelationDto, SerieUpdateDto, Status,
};

use super::{Fields, Overwrite, normalize};

/// What the source has for a serie, in the ids of the server. What is empty here is left as it is stored.
#[derive(Debug, Default)]
pub struct Incoming {
    pub description: Option<String>,
    pub status: Option<Status>,
    pub alternative_titles: Vec<AlternativeTitleDto>,
    pub tag_ids: Vec<i64>,
    pub persons: Vec<SeriePersonDto>,
    pub relations: Vec<SerieRelationDto>,
    pub similar_serie_ids: Vec<i64>,
}

/// The pairs of series the run linked, either way round: the server gives a link back to the other serie.
#[derive(Debug, Default)]
pub struct Linked {
    relations: HashSet<(i64, i64)>,
    similar: HashSet<(i64, i64)>,
}

fn pair(a: i64, b: i64) -> (i64, i64) {
    (a.min(b), a.max(b))
}

impl Linked {
    /// Notes the links `update` added to the serie, once the server took it.
    pub fn note(&mut self, serie: &SerieDto, update: &SerieUpdateDto) {
        let had = |id: i64| serie.relations.iter().any(|known| known.related_serie_id == id);
        let added = update.relations.iter().map(|relation| relation.related_serie_id);
        self.relations
            .extend(added.filter(|id| !had(*id)).map(|id| pair(serie.id, id)));
        let added = update.similar_serie_ids.iter().copied();
        self.similar.extend(
            added
                .filter(|id| !serie.similar_serie_ids.contains(id))
                .map(|id| pair(serie.id, id)),
        );
    }
}

/// Whether a text counts as empty.
pub fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// Whether a list holds nothing but what the run put there.
fn is_unfilled<T>(list: &[T], own: impl Fn(&T) -> bool) -> bool {
    list.iter().all(own)
}

/// The fields to write and how, as the run was told.
#[derive(Debug, Clone, Copy)]
pub struct Merge {
    pub fields: Fields,
    pub overwrite: Overwrite,
}

impl Merge {
    /// Whether a field imported is empty, the images and the details of the persons aside.
    pub fn lacks(&self, serie: &SerieDto, linked: &Linked) -> bool {
        let fields = self.fields;
        (fields.description && is_blank(&serie.description))
            || (fields.status && serie.status == Status::Ongoing)
            || (fields.alternative_titles && serie.alternative_titles.is_empty())
            || (fields.tags && serie.tag_ids.is_empty())
            || (fields.persons && serie.persons.is_empty())
            || (fields.relations && unrelated(serie, linked))
            || (fields.similar && without_similar(serie, linked))
    }

    /// Whether a field that is not a list is written: always when replacing, else only where there is nothing.
    pub fn writes(&self, empty: bool) -> bool {
        self.overwrite == Overwrite::Replace || empty
    }

    /// The update that writes `incoming` to the serie, its dates kept; `None` when it would change nothing.
    pub fn update(&self, serie: &SerieDto, incoming: Incoming, linked: &Linked) -> Option<SerieUpdateDto> {
        let fields = self.fields;
        let stored = update_of(serie);
        let mut update = stored.clone();
        if let Some(description) = incoming.description
            && fields.description
            && self.writes(is_blank(&serie.description))
        {
            update.description = description;
        }
        if let Some(status) = incoming.status
            && fields.status
            && self.writes(serie.status == Status::Ongoing)
        {
            update.status = status;
        }
        if fields.alternative_titles {
            // Its own title is no alternative.
            let own = normalize(&serie.title);
            let mut titles = incoming.alternative_titles;
            titles.retain(|title| normalize(&title.name) != own);
            let empty = serie.alternative_titles.is_empty();
            self.list(&mut update.alternative_titles, titles, empty, |a, b| {
                a.name.to_lowercase() == b.name.to_lowercase()
            });
        }
        if fields.tags {
            let empty = serie.tag_ids.is_empty();
            self.list(&mut update.tag_ids, incoming.tag_ids, empty, |a, b| a == b);
        }
        if fields.persons {
            let empty = serie.persons.is_empty();
            self.list(&mut update.persons, incoming.persons, empty, |a, b| a == b);
        }
        if fields.relations {
            let empty = unrelated(serie, linked);
            self.list(&mut update.relations, incoming.relations, empty, |a, b| {
                a.related_serie_id == b.related_serie_id
            });
        }
        if fields.similar {
            let empty = without_similar(serie, linked);
            self.list(
                &mut update.similar_serie_ids,
                incoming.similar_serie_ids,
                empty,
                |a, b| a == b,
            );
        }
        let changed = serde_json::to_value(&update).ok() != serde_json::to_value(&stored).ok();
        changed.then_some(update)
    }

    /// `incoming` written over `current`; `same` tells two elements for one. `empty` is whether the serie had none of its
    /// own: what the run put there stays.
    fn list<T>(&self, current: &mut Vec<T>, incoming: Vec<T>, empty: bool, same: impl Fn(&T, &T) -> bool) {
        if incoming.is_empty() || (self.overwrite == Overwrite::FillEmpty && !empty) {
            return;
        }
        if self.overwrite == Overwrite::Replace || current.is_empty() {
            *current = incoming;
            return;
        }
        for element in incoming {
            if !current.iter().any(|known| same(known, &element)) {
                current.push(element);
            }
        }
    }
}

fn unrelated(serie: &SerieDto, linked: &Linked) -> bool {
    is_unfilled(&serie.relations, |relation| {
        linked.relations.contains(&pair(serie.id, relation.related_serie_id))
    })
}

fn without_similar(serie: &SerieDto, linked: &Linked) -> bool {
    is_unfilled(&serie.similar_serie_ids, |id| {
        linked.similar.contains(&pair(serie.id, *id))
    })
}

/// What a serie update keeps of the serie: everything, its dates included.
fn update_of(serie: &SerieDto) -> SerieUpdateDto {
    SerieUpdateDto {
        title: serie.title.clone(),
        description: serie.description.clone(),
        library_id: serie.library_id,
        status: serie.status,
        tag_ids: serie.tag_ids.clone(),
        persons: serie.persons.clone(),
        age_rating_id: serie.age_rating_id,
        is_age_rating_manual: serie.is_age_rating_manual,
        alternative_titles: serie.alternative_titles.clone(),
        relations: serie.relations.clone(),
        similar_serie_ids: serie.similar_serie_ids.clone(),
        creation: Some(serie.creation),
        // Kept: it orders the series that got a chapter last.
        last_modification: Some(serie.last_modification),
    }
}

#[cfg(test)]
mod tests {
    use manax_library::chrono::Utc;
    use manax_library::dto::serie::SerieRelationType;

    use super::*;

    const LISTS: Fields = Fields {
        description: false,
        status: false,
        alternative_titles: false,
        tags: true,
        persons: false,
        poster: false,
        banner: false,
        relations: true,
        similar: true,
        person_details: false,
    };

    fn serie(id: i64, tags: &[i64], related: &[i64]) -> SerieDto {
        SerieDto {
            id,
            persons: Vec::new(),
            tag_ids: tags.to_vec(),
            library_id: None,
            title: "Title".into(),
            description: String::new(),
            status: Status::Ongoing,
            creation: Utc::now(),
            last_modification: Utc::now(),
            age_rating_id: None,
            is_age_rating_manual: false,
            alternative_titles: Vec::new(),
            relations: related.iter().map(|id| sequel(*id)).collect(),
            similar_serie_ids: related.to_vec(),
            chapter_count: 0,
        }
    }

    fn sequel(related_serie_id: i64) -> SerieRelationDto {
        SerieRelationDto {
            related_serie_id,
            relation_type: SerieRelationType::Sequel,
        }
    }

    fn links(ids: &[i64]) -> Incoming {
        Incoming {
            relations: ids.iter().map(|id| sequel(*id)).collect(),
            similar_serie_ids: ids.to_vec(),
            ..Incoming::default()
        }
    }

    fn merge(overwrite: Overwrite) -> Merge {
        Merge {
            fields: LISTS,
            overwrite,
        }
    }

    /// The series related and similar after the update, when there is one.
    fn linked_after(update: Option<SerieUpdateDto>) -> Option<(Vec<i64>, Vec<i64>)> {
        let update = update?;
        let related = update.relations.iter().map(|relation| relation.related_serie_id);
        Some((related.collect(), update.similar_serie_ids))
    }

    #[test]
    fn lists_are_filled_merged_or_replaced() {
        let write = |overwrite, current: &[i64], incoming: &[i64]| {
            let incoming = Incoming {
                tag_ids: incoming.to_vec(),
                ..Incoming::default()
            };
            let update = merge(overwrite).update(&serie(1, current, &[]), incoming, &Linked::default());
            update.map(|update| update.tag_ids)
        };
        assert_eq!(write(Overwrite::FillEmpty, &[1], &[2]), None);
        assert_eq!(write(Overwrite::FillEmpty, &[], &[2]), Some(vec![2]));
        assert_eq!(write(Overwrite::Merge, &[1, 2], &[2, 3]), Some(vec![1, 2, 3]));
        assert_eq!(write(Overwrite::Merge, &[1, 2], &[2]), None);
        assert_eq!(write(Overwrite::Replace, &[1, 2], &[3]), Some(vec![3]));
        assert_eq!(write(Overwrite::Replace, &[1, 2], &[]), None);
    }

    /// Serie 2 was linked to serie 1, which the server gave back to serie 1 before its turn.
    #[test]
    fn a_link_the_run_made_from_the_other_serie_does_not_fill_the_list() {
        let merge = merge(Overwrite::FillEmpty);
        let other = serie(2, &[7], &[]);
        let update = merge.update(&other, links(&[1]), &Linked::default()).unwrap();
        let mut linked = Linked::default();
        linked.note(&other, &update);

        let first = serie(1, &[7], &[2]);
        assert!(merge.lacks(&first, &linked));
        let update = merge.update(&first, links(&[2, 3]), &linked);
        assert_eq!(linked_after(update), Some((vec![2, 3], vec![2, 3])));
    }

    #[test]
    fn a_link_of_the_users_own_fills_the_list() {
        let merge = merge(Overwrite::FillEmpty);
        let mut linked = Linked::default();
        let held = serie(1, &[7], &[9]);
        // Kept by an update: not one the run made.
        let update = merge.update(&held, links(&[2]), &linked);
        assert!(update.is_none());
        linked.note(&held, &update_of(&held));
        assert!(!merge.lacks(&held, &linked));
        assert!(merge.update(&held, links(&[2]), &linked).is_none());
    }
}
