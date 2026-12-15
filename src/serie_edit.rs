//! The popup editing a serie: the form, kept here for what it holds several of, saved as
//! the serie, then its relations on the series at the other end, then its volumes.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::age_rating::AgeRatingDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::{
    AlternativeTitleDto, SeriePersonDto, SerieRelationDto, SerieRelationType, SerieUpdateDto, Status,
};
use manax_library::dto::volume::{SerieVolumesEditDto, VolumeDto, VolumeEditDto, VolumeUpdateDto, volume_range};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::app::App;
use crate::browse::full_name;
use crate::images::{decode_to_cover, decode_to_width};
use crate::popup::{self, Form, Popup};
use crate::prepare;
use crate::runtime::{background, compute};
use crate::{
    AgeOption, AppWindow, InverseRow, Pick, PickGroup, PopupData, PopupKind, SerieEditData, TitleRow, VolumeEditRow,
    collate,
};

/// The fields holding several things, as the view numbers them.
const TAGS: i32 = 0;
const PERSONS: i32 = 1;
const RELATIONS: i32 = 2;
const SIMILAR: i32 = 3;

/// The most a search offers.
const MATCHES: usize = 12;

/// The sizes of the previews, in logical pixels.
const POSTER: (f32, f32) = (130.0, 195.0);
const BANNER_WIDTH: f32 = 680.0;

const RELATION_TYPES: [SerieRelationType; 5] = [
    SerieRelationType::Prequel,
    SerieRelationType::Sequel,
    SerieRelationType::SideStory,
    SerieRelationType::MainStory,
    SerieRelationType::SpinOff,
];

/// What the app keeps of the form; the popup owns it.
#[derive(Default)]
pub struct Slot {
    open: RefCell<Weak<Edit>>,
    /// What the form needs is being fetched.
    opening: Cell<bool>,
}

struct Edit {
    serie_id: i64,
    title: String,
    library_id: Option<i64>,
    age_rating_id: Option<i64>,
    /// As the form was opened; `None` when they may not be edited or could not be loaded.
    volumes: Option<Vec<VolumeDto>>,
    relations_before: Vec<SerieRelationDto>,
    draft: RefCell<Draft>,
    /// What was searched, by field and group.
    queries: RefCell<HashMap<(i32, i32), String>>,
    /// The role of each group of persons.
    roles: RefCell<Vec<(i64, String)>>,
    /// The series whose inverse relation is to be asked, once saved.
    ambiguous: RefCell<Vec<i64>>,
}

/// What the form holds several of.
#[derive(Default)]
struct Draft {
    tags: Vec<i64>,
    persons: Vec<SeriePersonDto>,
    relations: Vec<SerieRelationDto>,
    similar: Vec<i64>,
}

impl Draft {
    /// `group` is the person role or the relation type.
    fn add(&mut self, field: i32, group: i64, id: i64) {
        self.remove(field, group, id);
        match field {
            TAGS => self.tags.push(id),
            PERSONS => self.persons.push(SeriePersonDto {
                person_id: id,
                person_role_id: group,
            }),
            RELATIONS => {
                // A pair of series stands in one relation at a time.
                self.relations.retain(|relation| relation.related_serie_id != id);
                if let Some(&relation_type) = RELATION_TYPES.get(group as usize) {
                    self.relations.push(SerieRelationDto {
                        related_serie_id: id,
                        relation_type,
                    });
                }
            }
            _ => self.similar.push(id),
        }
    }

    fn remove(&mut self, field: i32, group: i64, id: i64) {
        match field {
            TAGS => self.tags.retain(|&tag| tag != id),
            PERSONS => self
                .persons
                .retain(|person| person.person_id != id || person.person_role_id != group),
            RELATIONS => self
                .relations
                .retain(|relation| relation.related_serie_id != id || relation.relation_type as i64 != group),
            _ => self.similar.retain(|&serie| serie != id),
        }
    }

    fn chosen(&self, field: i32, group: i64) -> Vec<i64> {
        match field {
            TAGS => self.tags.clone(),
            PERSONS => self
                .persons
                .iter()
                .filter(|person| person.person_role_id == group)
                .map(|person| person.person_id)
                .collect(),
            RELATIONS => self
                .relations
                .iter()
                .filter(|relation| relation.relation_type as i64 == group)
                .map(|relation| relation.related_serie_id)
                .collect(),
            _ => self.similar.clone(),
        }
    }
}

impl Slot {
    fn edit(&self) -> Option<Rc<Edit>> {
        self.open.borrow().upgrade()
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<SerieEditData>();

    let weak = Rc::downgrade(app);
    data.on_search(move |field, group, text| {
        let Some(app) = weak.upgrade() else { return };
        let Some(edit) = app.serie_edit.edit() else { return };
        edit.queries.borrow_mut().insert((field, group), text.into());
        show_field(&app, &edit, field);
    });
    let weak = Rc::downgrade(app);
    data.on_pick(move |field, group, id| {
        let Some(app) = weak.upgrade() else { return };
        let Some(edit) = app.serie_edit.edit() else { return };
        edit.queries.borrow_mut().remove(&(field, group));
        let key = edit.group_key(field, group);
        edit.draft.borrow_mut().add(field, key, id.into());
        show_field(&app, &edit, field);
    });
    let weak = Rc::downgrade(app);
    data.on_unpick(move |field, group, id| {
        let Some(app) = weak.upgrade() else { return };
        let Some(edit) = app.serie_edit.edit() else { return };
        let key = edit.group_key(field, group);
        edit.draft.borrow_mut().remove(field, key, id.into());
        show_field(&app, &edit, field);
    });

    let on = |work: fn(&Rc<App>)| {
        let weak = Rc::downgrade(app);
        move || {
            if let Some(app) = weak.upgrade() {
                work(&app);
            }
        }
    };
    data.on_add_title(on(|app| {
        let window = app.window();
        let titles = window.global::<SerieEditData>().get_titles();
        if let Some(titles) = titles.as_any().downcast_ref::<VecModel<TitleRow>>() {
            titles.push(TitleRow::default());
        }
    }));
    data.on_add_volume(on(|app| {
        let window = app.window();
        let volumes = window.global::<SerieEditData>().get_volumes();
        if let Some(volumes) = volumes.as_any().downcast_ref::<VecModel<VolumeEditRow>>() {
            let first = next_volume_start(volumes.iter().map(|row| row.last));
            volumes.push(VolumeEditRow {
                first: first.to_string().into(),
                last: first.to_string().into(),
                removable: true,
                ..VolumeEditRow::default()
            });
        }
        popup::revalidate(app);
    }));
    data.on_replace_poster(on(|app| replace_image(app, Picture::Poster)));
    data.on_replace_banner(on(|app| replace_image(app, Picture::Banner)));

    let weak = Rc::downgrade(app);
    data.on_remove_title(move |index| {
        let Some(app) = weak.upgrade() else { return };
        let window = app.window();
        let titles = window.global::<SerieEditData>().get_titles();
        if let Some(titles) = titles.as_any().downcast_ref::<VecModel<TitleRow>>()
            && (index as usize) < titles.row_count()
        {
            titles.remove(index as usize);
        }
    });
    let weak = Rc::downgrade(app);
    data.on_remove_volume(move |index| {
        let Some(app) = weak.upgrade() else { return };
        let window = app.window();
        let volumes = window.global::<SerieEditData>().get_volumes();
        if let Some(volumes) = volumes.as_any().downcast_ref::<VecModel<VolumeEditRow>>()
            && (index as usize) < volumes.row_count()
        {
            volumes.remove(index as usize);
        }
        popup::revalidate(&app);
    });
}

/// Fetches what the store does not keep, then shows the form.
pub fn open(app: &Rc<App>, serie_id: i64) {
    let store = app.store();
    if !store.can(Permission::WriteSeries) || app.serie_edit.opening.get() {
        return;
    }
    let Some(api) = app.api() else { return };
    let wants_volumes = store.feature(FeatureType::Volumes)
        && store.can(Permission::WriteVolumes)
        && store.can(Permission::ReadVolumes);
    let wants_ratings = store.feature(FeatureType::AgeRating) && store.can(Permission::ReadAgeRatings);
    app.serie_edit.opening.set(true);
    let app = app.clone();
    App::spawn(async move {
        let (volumes, ratings) = background(async move {
            let volumes = match wants_volumes {
                true => Some(api.serie_volumes(serie_id).await),
                false => None,
            };
            let ratings = match wants_ratings {
                true => Some(api.age_ratings().await),
                false => None,
            };
            (volumes, ratings)
        })
        .await;
        app.serie_edit.opening.set(false);
        // What could not be loaded is left out of the form, and kept as it is.
        let volumes = volumes.and_then(|result| result.map_err(|error| app.failed(&error)).ok());
        let ratings = ratings.and_then(|result| result.map_err(|error| app.failed(&error)).ok());
        // Left meanwhile.
        if app.current_serie().is_some_and(|page| page.serie_id() == serie_id) {
            show(&app, serie_id, volumes, ratings);
        }
    });
}

fn show(app: &Rc<App>, serie_id: i64, volumes: Option<Vec<VolumeDto>>, ratings: Option<Vec<AgeRatingDto>>) {
    let store = app.store();
    let Some(serie) = store.serie(serie_id) else { return };
    let mut roles: Vec<(i64, String)> = store
        .person_roles()
        .unwrap_or_default()
        .iter()
        .map(|role| (role.id, role.name.clone()))
        .collect();
    roles.sort_by(|a, b| collate::compare(&a.1, &b.1).then(a.0.cmp(&b.0)));

    let edit = Rc::new(Edit {
        serie_id,
        title: serie.title.clone(),
        library_id: serie.library_id,
        age_rating_id: serie.age_rating_id,
        relations_before: serie.relations.clone(),
        draft: RefCell::new(Draft {
            tags: serie.tag_ids.clone(),
            persons: serie.persons.clone(),
            relations: serie.relations.clone(),
            similar: serie.similar_serie_ids.clone(),
        }),
        queries: RefCell::default(),
        roles: RefCell::new(roles),
        ambiguous: RefCell::default(),
        volumes,
    });

    let state = edit.clone();
    let weak = Rc::downgrade(app);
    // The call reads the form as it is when confirmed.
    let popup = Popup::new(PopupKind::Serie, move |api, _| {
        let work = weak.upgrade().map(|app| prepare(&app, &state));
        async move {
            match work {
                Some(work) => work.save(&api).await,
                None => Ok(()),
            }
        }
    })
    .then({
        let edit = edit.clone();
        move |app| ask_inverses(app, &edit)
    });

    popup::close(app);
    let window = app.window();
    let data = window.global::<SerieEditData>();
    data.set_tab(0);
    data.set_title(serie.title.as_str().into());
    data.set_description(serie.description.as_str().into());
    data.set_status(serie.status as i32);
    let mut libraries = store.libraries().unwrap_or_default();
    libraries.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
    data.set_libraries(options(libraries.iter().map(|library| (library.id, &library.name))));
    data.set_library(serie.library_id.map_or(-1, |id| id as i32));
    data.set_show_age_rating(ratings.is_some());
    let mut ratings = ratings.unwrap_or_default();
    ratings.sort_by_key(|rating| (rating.value, rating.id));
    data.set_age_ratings(options(ratings.iter().map(|rating| (rating.id, &rating.name))));
    data.set_age_rating(serie.age_rating_id.map_or(-1, |id| id as i32));
    data.set_age_rating_manual(serie.is_age_rating_manual);
    data.set_show_tags(store.can(Permission::ReadTags));
    data.set_show_related(store.feature(FeatureType::RelatedSeries));
    data.set_show_volumes(edit.volumes.is_some());
    data.set_show_people(store.feature(FeatureType::Persons) && store.can(Permission::ReadPersons));
    data.set_show_banner(store.feature(FeatureType::Banners));
    let titles: Vec<TitleRow> = serie
        .alternative_titles
        .iter()
        .map(|title| TitleRow {
            name: title.name.as_str().into(),
            language: title.language.as_str().into(),
        })
        .collect();
    data.set_titles(model(titles));
    let removable = store.can(Permission::DeleteVolumes);
    let rows: Vec<VolumeEditRow> = edit
        .volumes
        .iter()
        .flatten()
        .map(|volume| VolumeEditRow {
            id: volume.id as i32,
            title: volume.title.as_str().into(),
            first: volume.start_index.to_string().into(),
            last: volume.end_index.to_string().into(),
            removable,
        })
        .collect();
    data.set_volumes(model(rows));
    data.set_volume_error(SharedString::default());
    data.set_poster(Default::default());
    data.set_banner(Default::default());
    data.set_uploading(false);
    data.set_image_error(SharedString::default());

    // Before the popup, which checks the form as it opens.
    *app.serie_edit.open.borrow_mut() = Rc::downgrade(&edit);
    for field in [TAGS, PERSONS, RELATIONS, SIMILAR] {
        set_field(app, &edit, field);
    }
    popup::open(app, popup, Form::default());
    load_image(app, &edit, Picture::Poster);
    if store.feature(FeatureType::Banners) {
        load_image(app, &edit, Picture::Banner);
    }
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

fn options<'a>(entries: impl Iterator<Item = (i64, &'a String)>) -> ModelRc<AgeOption> {
    model(
        entries
            .map(|(id, name)| AgeOption {
                id: id as i32,
                name: name.as_str().into(),
            })
            .collect(),
    )
}

impl Edit {
    /// The person role or relation type of a group of a field.
    fn group_key(&self, field: i32, group: i32) -> i64 {
        match field {
            PERSONS => self.roles.borrow().get(group as usize).map_or(-1, |role| role.0),
            _ => group.into(),
        }
    }
}

/// Everything a field can hold, by name.
fn candidates(app: &Rc<App>, edit: &Edit, field: i32) -> Vec<(i64, String, Color)> {
    let store = app.store();
    let none = Color::default();
    let mut all: Vec<(i64, String, Color)> = match field {
        TAGS => store
            .tags()
            .unwrap_or_default()
            .iter()
            .map(|tag| {
                let color = Color::from_argb_encoded(tag.color_argb as u32);
                (tag.id, tag.name.clone(), color)
            })
            .collect(),
        PERSONS => store
            .persons()
            .unwrap_or_default()
            .iter()
            .map(|person| (person.id, full_name(person), none))
            .collect(),
        _ => store
            .series()
            .unwrap_or_default()
            .iter()
            .filter(|serie| serie.id != edit.serie_id)
            .map(|serie| (serie.id, serie.title.clone(), none))
            .collect(),
    };
    all.sort_by(|a, b| collate::compare(&a.1, &b.1).then(a.0.cmp(&b.0)));
    all
}

/// The names holding what was searched, those chosen aside.
fn matches<'a>(
    all: &'a [(i64, String, Color)],
    chosen: &'a [i64],
    query: &str,
) -> impl Iterator<Item = &'a (i64, String, Color)> {
    let query = query.trim().to_lowercase();
    all.iter()
        .filter(move |(id, name, _)| !query.is_empty() && !chosen.contains(id) && name.to_lowercase().contains(&query))
        .take(MATCHES)
}

fn groups(app: &Rc<App>, edit: &Edit, field: i32) -> Vec<PickGroup> {
    let all = candidates(app, edit, field);
    let keys: Vec<(i64, String)> = match field {
        PERSONS => edit.roles.borrow().clone(),
        RELATIONS => (0..RELATION_TYPES.len() as i64)
            .map(|key| (key, String::new()))
            .collect(),
        _ => vec![(0, String::new())],
    };
    let pick = |(id, name, color): &(i64, String, Color)| Pick {
        id: *id as i32,
        name: name.as_str().into(),
        color: *color,
    };
    keys.iter()
        .enumerate()
        .map(|(index, (key, label))| {
            let chosen = edit.draft.borrow().chosen(field, *key);
            let queries = edit.queries.borrow();
            let query = queries.get(&(field, index as i32)).map_or("", String::as_str);
            PickGroup {
                label: label.as_str().into(),
                relation: if field == RELATIONS { *key as i32 } else { -1 },
                // In the order of the names; what is unknown here is kept, unseen.
                chosen: model(all.iter().filter(|entry| chosen.contains(&entry.0)).map(pick).collect()),
                matches: model(matches(&all, &chosen, query).map(pick).collect()),
            }
        })
        .collect()
}

fn field_model(data: &SerieEditData, field: i32) -> ModelRc<PickGroup> {
    match field {
        TAGS => data.get_tags(),
        PERSONS => data.get_persons(),
        RELATIONS => data.get_relations(),
        _ => data.get_similar(),
    }
}

fn set_field(app: &Rc<App>, edit: &Edit, field: i32) {
    let groups = model(groups(app, edit, field));
    let window = app.window();
    let data = window.global::<SerieEditData>();
    match field {
        TAGS => data.set_tags(groups),
        PERSONS => data.set_persons(groups),
        RELATIONS => data.set_relations(groups),
        _ => data.set_similar(groups),
    }
}

/// Updates the groups in place, which keeps what is typed in them.
fn show_field(app: &Rc<App>, edit: &Edit, field: i32) {
    let groups = groups(app, edit, field);
    let window = app.window();
    let shown = field_model(&window.global::<SerieEditData>(), field);
    for (index, group) in groups.into_iter().enumerate() {
        shown.set_row_data(index, group);
    }
}

/// Whether the form can be saved; sets what is wrong with its volumes.
pub fn check(app: &Rc<App>) -> bool {
    let Some(edit) = app.serie_edit.edit() else {
        return false;
    };
    let window = app.window();
    let data = window.global::<SerieEditData>();
    let error = edit
        .volumes
        .as_ref()
        .and_then(|_| volumes_error(&data.get_volumes().iter().collect::<Vec<_>>()));
    data.set_volume_error(error.unwrap_or_default().into());
    error.is_none() && !data.get_title().trim().is_empty()
}

fn index(text: &str) -> Option<u32> {
    text.trim().parse().ok()
}

fn next_volume_start(lasts: impl Iterator<Item = SharedString>) -> u32 {
    lasts
        .filter_map(|last| index(&last))
        .max()
        .map_or(1, |last| last.saturating_add(1))
}

/// The name of the `ErrorCode` the server would answer.
fn volumes_error(rows: &[VolumeEditRow]) -> Option<&'static str> {
    let ranges: Option<Vec<(u32, u32)>> = rows
        .iter()
        .map(|row| Some((index(&row.first)?, index(&row.last)?)))
        .collect();
    match ranges {
        Some(ranges) => volume_range::check(ranges).err().map(|code| code.name()),
        None => Some("InvalidVolumeData"),
    }
}

/// What the form changed in the volumes, only the fields it changed, so that a change made elsewhere meanwhile is
/// kept. The rows have been checked.
fn volumes_edit(original: &[VolumeDto], rows: &[VolumeEditRow]) -> SerieVolumesEditDto {
    let mut edit = SerieVolumesEditDto {
        deleted: original
            .iter()
            .map(|volume| volume.id)
            .filter(|&id| rows.iter().all(|row| i64::from(row.id) != id))
            .collect(),
        ..SerieVolumesEditDto::default()
    };
    for row in rows {
        let title = row.title.trim().to_owned();
        let (Some(start_index), Some(end_index)) = (index(&row.first), index(&row.last)) else {
            continue;
        };
        let Some(volume) = original.iter().find(|volume| volume.id == i64::from(row.id)) else {
            edit.created.push(VolumeUpdateDto {
                title,
                start_index,
                end_index,
            });
            continue;
        };
        // Trimmed like the form's, or a stored title with spaces around it would count as changed.
        let title_changed = title != volume.title.trim();
        let range_changed = (start_index, end_index) != (volume.start_index, volume.end_index);
        if title_changed || range_changed {
            edit.updated.push(VolumeEditDto {
                id: volume.id,
                title: title_changed.then_some(title),
                start_index: range_changed.then_some(start_index),
                end_index: range_changed.then_some(end_index),
            });
        }
    }
    edit
}

/// The relations `serie_id` of another serie may get back from a relation of `serie_id` to it.
fn inverses(relation_type: SerieRelationType) -> &'static [SerieRelationType] {
    use SerieRelationType::{MainStory, Prequel, Sequel, SideStory, SpinOff};
    match relation_type {
        Prequel => &[Sequel],
        Sequel => &[Prequel],
        SideStory | SpinOff => &[MainStory],
        MainStory => &[SideStory, SpinOff],
    }
}

/// The change of the relations of one serie, towards the edited one.
#[derive(Debug, PartialEq)]
struct Mirror {
    target: i64,
    add: Option<SerieRelationType>,
    remove: Vec<SerieRelationType>,
}

/// What the other series are to get, and those whose inverse is to be asked.
fn mirror_plan(before: &[SerieRelationDto], after: &[SerieRelationDto]) -> (Vec<Mirror>, Vec<i64>) {
    let has = |relations: &[SerieRelationDto], wanted: &SerieRelationDto| {
        relations.iter().any(|relation| {
            relation.related_serie_id == wanted.related_serie_id && relation.relation_type == wanted.relation_type
        })
    };
    let mut plan: Vec<Mirror> = Vec::new();
    let mut ambiguous = Vec::new();
    fn mirror(plan: &mut Vec<Mirror>, target: i64) -> &mut Mirror {
        let position = plan.iter().position(|mirror| mirror.target == target);
        let position = position.unwrap_or_else(|| {
            plan.push(Mirror {
                target,
                add: None,
                remove: Vec::new(),
            });
            plan.len() - 1
        });
        &mut plan[position]
    }
    for relation in after.iter().filter(|relation| !has(before, relation)) {
        match inverses(relation.relation_type) {
            [inverse] => mirror(&mut plan, relation.related_serie_id).add = Some(*inverse),
            _ => ambiguous.push(relation.related_serie_id),
        }
    }
    for relation in before.iter().filter(|relation| !has(after, relation)) {
        for &candidate in inverses(relation.relation_type) {
            // A relation still there can be the reason this inverse exists.
            let justified = after.iter().any(|kept| {
                kept.related_serie_id == relation.related_serie_id && inverses(kept.relation_type).contains(&candidate)
            });
            if !justified {
                mirror(&mut plan, relation.related_serie_id).remove.push(candidate);
            }
        }
    }
    (plan, ambiguous)
}

/// The relations of the target once mirrored; `None` when they do not change.
fn mirrored(relations: &[SerieRelationDto], serie_id: i64, mirror: &Mirror) -> Option<Vec<SerieRelationDto>> {
    let mut result = relations.to_vec();
    result.retain(|relation| relation.related_serie_id != serie_id || !mirror.remove.contains(&relation.relation_type));
    let mut changed = result.len() != relations.len();
    if let Some(relation_type) = mirror.add
        && !result
            .iter()
            .any(|relation| relation.related_serie_id == serie_id && relation.relation_type == relation_type)
    {
        // The inverse replaces what was there.
        result.retain(|relation| relation.related_serie_id != serie_id);
        result.push(SerieRelationDto {
            related_serie_id: serie_id,
            relation_type,
        });
        changed = true;
    }
    changed.then_some(result)
}

/// Only the relations are sent back, so a concurrent edit of the rest of the target survives.
async fn apply_mirrors(api: &Arc<ManaxApi>, serie_id: i64, mirrors: &[Mirror]) -> Result<(), ApiError> {
    for mirror in mirrors {
        let target = api.serie(mirror.target).await?;
        if let Some(relations) = mirrored(&target.relations, serie_id, mirror) {
            api.set_serie_relations(mirror.target, &relations).await?;
        }
    }
    Ok(())
}

struct Work {
    serie_id: i64,
    serie: SerieUpdateDto,
    mirrors: Vec<Mirror>,
    volumes: Option<SerieVolumesEditDto>,
}

impl Work {
    /// Can be tried again after a failure: only the volumes, last, cannot be sent twice, and they are all or nothing.
    async fn save(self, api: &Arc<ManaxApi>) -> Result<(), ApiError> {
        api.update_serie(self.serie_id, &self.serie).await?;
        apply_mirrors(api, self.serie_id, &self.mirrors).await?;
        if let Some(volumes) = &self.volumes
            && *volumes != SerieVolumesEditDto::default()
        {
            api.edit_serie_volumes(self.serie_id, volumes).await?;
        }
        Ok(())
    }
}

/// Reads the form.
fn prepare(app: &Rc<App>, edit: &Edit) -> Work {
    let window = app.window();
    let data = window.global::<SerieEditData>();
    let draft = edit.draft.borrow();
    let library = i64::from(data.get_library());
    let serie = SerieUpdateDto {
        title: data.get_title().trim().to_owned(),
        description: data.get_description().trim().to_owned(),
        library_id: Some(library).filter(|id| *id >= 0).or(edit.library_id),
        status: match data.get_status() {
            1 => Status::Completed,
            2 => Status::Hiatus,
            3 => Status::Cancelled,
            _ => Status::Ongoing,
        },
        tag_ids: draft.tags.clone(),
        persons: draft.persons.clone(),
        age_rating_id: match data.get_show_age_rating() {
            true => Some(i64::from(data.get_age_rating())).filter(|id| *id >= 0),
            false => edit.age_rating_id,
        },
        is_age_rating_manual: data.get_age_rating_manual(),
        alternative_titles: data
            .get_titles()
            .iter()
            .filter(|title| !title.name.trim().is_empty())
            .map(|title| AlternativeTitleDto {
                id: 0,
                name: title.name.trim().to_owned(),
                language: title.language.trim().to_owned(),
            })
            .collect(),
        relations: draft.relations.clone(),
        similar_serie_ids: draft.similar.clone(),
        creation: None,
        last_modification: None,
    };
    let (mirrors, ambiguous) = match data.get_show_related() {
        true => mirror_plan(&edit.relations_before, &serie.relations),
        false => Default::default(),
    };
    *edit.ambiguous.borrow_mut() = ambiguous;
    let volumes = edit
        .volumes
        .as_ref()
        .map(|original| volumes_edit(original, &data.get_volumes().iter().collect::<Vec<_>>()));
    Work {
        serie_id: edit.serie_id,
        serie,
        mirrors,
        volumes,
    }
}

/// Asks for the inverses that are not unique.
fn ask_inverses(app: &Rc<App>, edit: &Rc<Edit>) {
    let targets = edit.ambiguous.take();
    if targets.is_empty() {
        return;
    }
    let rows: Vec<InverseRow> = targets
        .iter()
        .map(|&id| InverseRow {
            title: app
                .store()
                .serie(id)
                .map(|serie| serie.title.as_str().into())
                .unwrap_or_default(),
            choice: -1,
        })
        .collect();
    let window = app.window();
    let data = window.global::<SerieEditData>();
    data.set_serie_title(edit.title.as_str().into());
    data.set_inverses(model(rows));

    let serie_id = edit.serie_id;
    let weak = Rc::downgrade(app);
    let popup = Popup::new(PopupKind::Inverse, move |api, _| {
        let mirrors: Vec<Mirror> = weak
            .upgrade()
            .map(|app| {
                let window = app.window();
                let rows = window.global::<SerieEditData>().get_inverses();
                targets
                    .iter()
                    .zip(rows.iter())
                    .filter_map(|(&target, row)| {
                        Some(Mirror {
                            target,
                            add: Some(*RELATION_TYPES.get(usize::try_from(row.choice).ok()?)?),
                            remove: Vec::new(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        async move { apply_mirrors(&api, serie_id, &mirrors).await }
    });
    popup::open(app, popup, Form::default());
}

#[derive(Clone, Copy, PartialEq)]
enum Picture {
    Poster,
    Banner,
}

fn load_image(app: &Rc<App>, edit: &Rc<Edit>, picture: Picture) {
    let Some(api) = app.api() else { return };
    let scale = app.window().window().scale_factor();
    let serie_id = edit.serie_id;
    let edit = Rc::downgrade(edit);
    let app = app.clone();
    App::spawn(async move {
        let result = background(async move {
            let bytes = match picture {
                Picture::Poster => api.serie_poster(serie_id).await?,
                Picture::Banner => api.serie_banner(serie_id).await?,
            };
            let Some(bytes) = bytes else {
                return Ok::<_, ApiError>(None);
            };
            let decoded = compute(move || match picture {
                Picture::Poster => decode_to_cover(&bytes, (POSTER.0 * scale) as u32, (POSTER.1 * scale) as u32),
                Picture::Banner => decode_to_width(&bytes, (BANNER_WIDTH * scale) as u32),
            })
            .await;
            Ok(decoded
                .inspect_err(|error| tracing::warn!(serie = serie_id, error = error.0, "unreadable image"))
                .ok())
        })
        .await;
        // Closed or replaced meanwhile.
        if !is_current(&app, &edit) {
            return;
        }
        match result {
            Ok(Some(pixels)) => {
                let window = app.window();
                let data = window.global::<SerieEditData>();
                match picture {
                    Picture::Poster => data.set_poster(pixels.into_image()),
                    Picture::Banner => data.set_banner(pixels.into_image()),
                }
            }
            Ok(None) => {}
            Err(error) => {
                app.failed(&error);
            }
        }
    });
}

fn is_current(app: &App, edit: &Weak<Edit>) -> bool {
    app.window().global::<PopupData>().get_kind() == PopupKind::Serie && app.serie_edit.open.borrow().ptr_eq(edit)
}

/// Asks for a file and sends it at once.
fn replace_image(app: &Rc<App>, picture: Picture) {
    let Some(edit) = app.serie_edit.edit() else { return };
    let Some(api) = app.api() else { return };
    let window = app.window();
    let data = window.global::<SerieEditData>();
    if data.get_uploading() {
        return;
    }
    data.set_uploading(true);
    data.set_image_error(SharedString::default());
    let weak = Rc::downgrade(&edit);
    let app = app.clone();
    App::spawn(async move {
        let file = rfd::AsyncFileDialog::new()
            .add_filter("Images", &["jpg", "jpeg", "png", "webp", "bmp", "gif"])
            .pick_file()
            .await;
        // The popup may be gone since the dialog opened.
        if !is_current(&app, &weak) {
            return;
        }
        let mut error = None;
        if let Some(file) = file {
            let serie_id = edit.serie_id;
            let name = file.file_name();
            let result = background(async move {
                let bytes = file.read().await;
                let kind = match picture {
                    Picture::Poster => prepare::Kind::Poster,
                    Picture::Banner => prepare::Kind::Banner,
                };
                let bytes = prepare::image(&api, bytes, kind).await?;
                match picture {
                    Picture::Poster => api.replace_serie_poster(serie_id, &bytes, &name).await,
                    Picture::Banner => api.replace_serie_banner(serie_id, &bytes, &name).await,
                }
            })
            .await;
            match result {
                Ok(()) => {
                    tracing::info!(serie = serie_id, "image replaced");
                    if is_current(&app, &weak) {
                        load_image(&app, &edit, picture);
                    }
                }
                Err(failure) => error = Some(app.failed(&failure)),
            }
        }
        if is_current(&app, &weak) {
            let window = app.window();
            let data = window.global::<SerieEditData>();
            data.set_uploading(false);
            data.set_image_error(error.unwrap_or_default().into());
        }
    });
}

#[cfg(test)]
mod tests {
    use manax_library::dto::serie::{SerieRelationDto, SerieRelationType};
    use manax_library::dto::volume::{VolumeDto, VolumeEditDto, VolumeUpdateDto};
    use slint::Color;

    use super::*;
    use SerieRelationType::{MainStory, Prequel, Sequel, SideStory, SpinOff};

    fn row(id: i32, title: &str, first: &str, last: &str) -> VolumeEditRow {
        VolumeEditRow {
            id,
            title: title.into(),
            first: first.into(),
            last: last.into(),
            removable: true,
        }
    }

    fn volume(id: i64, title: &str, start_index: u32, end_index: u32) -> VolumeDto {
        VolumeDto {
            id,
            serie_id: 1,
            start_index,
            end_index,
            title: title.into(),
        }
    }

    fn relation(related_serie_id: i64, relation_type: SerieRelationType) -> SerieRelationDto {
        SerieRelationDto {
            related_serie_id,
            relation_type,
        }
    }

    fn pairs(relations: &[SerieRelationDto]) -> Vec<(i64, SerieRelationType)> {
        relations
            .iter()
            .map(|relation| (relation.related_serie_id, relation.relation_type))
            .collect()
    }

    #[test]
    fn only_the_changed_volume_fields_are_sent() {
        let original = [
            volume(1, " a ", 1, 2),
            volume(2, "b", 3, 4),
            volume(3, "c", 5, 6),
            volume(4, "d", 7, 8),
        ];
        let rows = [
            row(1, "a", "1", "2"),
            row(2, "B", "3", "4"),
            row(3, "c", "5", "7"),
            row(0, " new ", "9", "9"),
        ];
        let edit = volumes_edit(&original, &rows);
        assert_eq!(edit.deleted, [4]);
        let changed = |id, title: Option<&str>, range: Option<(u32, u32)>| VolumeEditDto {
            id,
            title: title.map(str::to_owned),
            start_index: range.map(|range| range.0),
            end_index: range.map(|range| range.1),
        };
        assert_eq!(
            edit.updated,
            [changed(2, Some("B"), None), changed(3, None, Some((5, 7)))]
        );
        assert_eq!(
            edit.created,
            [VolumeUpdateDto {
                title: "new".into(),
                start_index: 9,
                end_index: 9
            }]
        );
    }

    #[test]
    fn volume_rows_are_checked_as_the_server_does() {
        assert_eq!(volumes_error(&[row(1, "", "1", "2"), row(2, "", "3", "3")]), None);
        assert_eq!(volumes_error(&[row(1, "", "", "2")]), Some("InvalidVolumeData"));
        assert_eq!(volumes_error(&[row(1, "", "3", "2")]), Some("InvalidVolumeData"));
        assert_eq!(
            volumes_error(&[row(1, "", "1", "3"), row(2, "", "3", "4")]),
            Some("VolumesCannotOverlap")
        );
        assert_eq!(next_volume_start(["4".into(), "x".into(), "2".into()].into_iter()), 5);
        assert_eq!(next_volume_start([].into_iter()), 1);
    }

    #[test]
    fn a_relation_is_given_back_to_the_other_serie() {
        let before = [relation(2, Sequel), relation(3, SideStory), relation(5, Prequel)];
        let after = [relation(3, SpinOff), relation(4, MainStory), relation(5, Prequel)];
        let (plan, ambiguous) = mirror_plan(&before, &after);
        // 3 goes from side story to spin-off: both are given back as main story, which stays.
        assert_eq!(
            plan,
            [
                Mirror {
                    target: 3,
                    add: Some(MainStory),
                    remove: Vec::new()
                },
                Mirror {
                    target: 2,
                    add: None,
                    remove: vec![Prequel]
                },
            ]
        );
        assert_eq!(ambiguous, [4]);
    }

    #[test]
    fn the_other_serie_keeps_its_other_relations() {
        let target = [relation(1, Prequel), relation(9, Sequel)];
        let add = |add, remove| Mirror { target: 2, add, remove };
        let result = mirrored(&target, 1, &add(Some(SideStory), Vec::new())).unwrap();
        assert_eq!(pairs(&result), [(9, Sequel), (1, SideStory)]);
        let result = mirrored(&target, 1, &add(None, vec![Prequel])).unwrap();
        assert_eq!(pairs(&result), [(9, Sequel)]);
        assert!(mirrored(&target, 1, &add(Some(Prequel), Vec::new())).is_none());
        assert!(mirrored(&target, 1, &add(None, vec![Sequel])).is_none());
    }

    #[test]
    fn a_serie_stands_in_one_relation_and_a_person_in_several_roles() {
        let mut draft = Draft::default();
        draft.add(RELATIONS, 0, 2);
        draft.add(RELATIONS, 1, 2);
        assert_eq!(draft.chosen(RELATIONS, 0), [0i64; 0]);
        assert_eq!(draft.chosen(RELATIONS, 1), [2]);
        draft.add(PERSONS, 10, 7);
        draft.add(PERSONS, 11, 7);
        draft.remove(PERSONS, 10, 7);
        assert_eq!(draft.chosen(PERSONS, 11), [7]);
        assert_eq!(draft.persons.len(), 1);
    }

    #[test]
    fn a_search_offers_what_is_not_chosen() {
        let all: Vec<(i64, String, Color)> = ["Berserk", "Monster", "Bersek"]
            .iter()
            .zip(1..)
            .map(|(name, id)| (id, (*name).to_owned(), Color::default()))
            .collect();
        let found: Vec<i64> = matches(&all, &[3], " BER ").map(|entry| entry.0).collect();
        assert_eq!(found, [1]);
        assert_eq!(matches(&all, &[], "").count(), 0);
    }
}
