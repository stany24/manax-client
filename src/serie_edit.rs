//! The popup editing a serie: the form, kept here for what it holds several of, saved as
//! the serie, then its volumes. The server gives the related series the inverse relations; one with several possible
//! inverses is asked afterwards.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::{
    AlternativeTitleDto, SerieDto, SeriePersonDto, SerieRelationDto, SerieRelationType, SerieUpdateDto, Status,
};
use manax_library::dto::volume::{SerieVolumesEditDto, VolumeDto, VolumeEditDto, VolumeUpdateDto, volume_range};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::app::{App, bind};
use crate::artwork::{self, Decode, Fetched};
use crate::browse::full_name;
use crate::popup::{self, Form, OpenPopup, Popup};
use crate::prepare;
use crate::store::{Change, Stage};
use crate::ui_int::{to_ui, ui_index};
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
                if let Some(&relation_type) = usize::try_from(group).ok().and_then(|group| RELATION_TYPES.get(group)) {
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

    data.on_search(bind!(app, |app, field, group, text| {
        let Some(edit) = app.serie_edit.edit() else { return };
        edit.queries.borrow_mut().insert((field, group), text.into());
        show_field(&app, &edit, field);
    }));
    data.on_pick(bind!(app, |app, field, group, id| {
        let Some(edit) = app.serie_edit.edit() else { return };
        edit.queries.borrow_mut().remove(&(field, group));
        let key = edit.group_key(field, group);
        edit.draft.borrow_mut().add(field, key, id.into());
        show_field(&app, &edit, field);
    }));
    data.on_unpick(bind!(app, |app, field, group, id| {
        let Some(edit) = app.serie_edit.edit() else { return };
        let key = edit.group_key(field, group);
        edit.draft.borrow_mut().remove(field, key, id.into());
        show_field(&app, &edit, field);
    }));

    let on = |work: fn(&Rc<App>)| bind!(app, |app| work(&app));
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

    data.on_remove_title(bind!(app, |app, index| {
        let window = app.window();
        let titles = window.global::<SerieEditData>().get_titles();
        if let Some(titles) = titles.as_any().downcast_ref::<VecModel<TitleRow>>()
            && let Some(index) = ui_index(index)
            && index < titles.row_count()
        {
            titles.remove(index);
        }
    }));
    data.on_remove_volume(bind!(app, |app, index| {
        let window = app.window();
        let volumes = window.global::<SerieEditData>().get_volumes();
        if let Some(volumes) = volumes.as_any().downcast_ref::<VecModel<VolumeEditRow>>()
            && let Some(index) = ui_index(index)
            && index < volumes.row_count()
        {
            volumes.remove(index);
        }
        popup::revalidate(&app);
    }));
}

/// Fetches what the store does not keep, then shows the form.
pub fn open(app: &Rc<App>, serie_id: i64) {
    let store = app.store();
    if !store.can(Permission::WriteSeries) || app.serie_edit.opening.get() {
        return;
    }
    let Some(session) = app.session() else { return };
    let wants_volumes = store.allows(Permission::WriteVolumes) && store.allows(Permission::ReadVolumes);
    app.serie_edit.opening.set(true);
    let app = app.clone();
    App::spawn(async move {
        let volumes = session
            .ask(|api| async move {
                match wants_volumes {
                    true => Some(api.serie_volumes(serie_id).await),
                    false => None,
                }
            })
            .await;
        app.serie_edit.opening.set(false);
        let Some(volumes) = volumes else { return };
        // What could not be loaded is left out of the form, and kept as it is.
        let volumes = volumes.and_then(|result| result.map_err(|error| session.failed(&error)).ok());
        // Left meanwhile.
        if app.current_serie().is_some_and(|page| page.serie_id() == serie_id) {
            show(&app, serie_id, volumes);
        }
    });
}

/// The whole form of a serie, as it was when opened.
struct SerieForm {
    edit: Rc<Edit>,
    serie: Rc<SerieDto>,
}

impl Form for SerieForm {
    type Value = Work;

    fn fill(&self, app: &Rc<App>) {
        let store = app.store();
        let window = app.window();
        let data = window.global::<SerieEditData>();
        data.set_tab(0);
        data.set_title(self.serie.title.as_str().into());
        data.set_description(self.serie.description.as_str().into());
        data.set_status(self.serie.status as i32);
        let mut libraries = store.libraries().unwrap_or_default();
        libraries.sort_by(|a, b| collate::compare(&a.name, &b.name).then(a.id.cmp(&b.id)));
        data.set_libraries(options(libraries.iter().map(|library| (library.id, &library.name))));
        data.set_library(self.serie.library_id.map_or(-1, to_ui));
        // Offered once they are loaded.
        data.set_show_age_rating(false);
        data.set_age_rating(self.serie.age_rating_id.map_or(-1, to_ui));
        data.set_age_rating_manual(self.serie.is_age_rating_manual);
        data.set_show_tags(store.can(Permission::ReadTags));
        data.set_show_related(store.feature(FeatureType::RelatedSeries));
        data.set_show_volumes(self.edit.volumes.is_some());
        data.set_show_people(store.allows(Permission::ReadPersons));
        data.set_show_banner(store.feature(FeatureType::Banners));
        let titles: Vec<TitleRow> = self
            .serie
            .alternative_titles
            .iter()
            .map(|title| TitleRow {
                name: title.name.as_str().into(),
                language: title.language.as_str().into(),
            })
            .collect();
        data.set_titles(model(titles));
        let removable = store.can(Permission::DeleteVolumes);
        let rows: Vec<VolumeEditRow> = self
            .edit
            .volumes
            .iter()
            .flatten()
            .map(|volume| VolumeEditRow {
                id: to_ui(volume.id),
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
        *app.serie_edit.open.borrow_mut() = Rc::downgrade(&self.edit);
        for field in [TAGS, PERSONS, RELATIONS, SIMILAR] {
            set_field(app, &self.edit, field);
        }
    }

    fn changed(&self, app: &Rc<App>) {
        let error = self.edit.volumes_error(app);
        app.window()
            .global::<SerieEditData>()
            .set_volume_error(error.unwrap_or_default().into());
    }

    fn read(&self, app: &Rc<App>) -> Option<Work> {
        let titled = !app.window().global::<SerieEditData>().get_title().trim().is_empty();
        (titled && self.edit.volumes_error(app).is_none()).then(|| prepare(app, &self.edit))
    }
}

fn show(app: &Rc<App>, serie_id: i64, volumes: Option<Vec<VolumeDto>>) {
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

    let form = SerieForm {
        edit: edit.clone(),
        serie,
    };
    let popup = Popup::new(PopupKind::Serie, form, |api, work| async move { work.save(&api).await }).then({
        let edit = edit.clone();
        move |app, (), open| {
            if open {
                ask_inverses(app, &edit);
            }
        }
    });

    let popup = popup::open(app, popup);
    if store.allows(Permission::ReadAgeRatings) {
        store.subscribe(&popup, |app, popup, change| {
            if *change == Change::AgeRatings {
                show_age_ratings(app, popup);
            }
        });
        show_age_ratings(app, &popup);
        store.ensure_age_ratings(app);
    }
    load_image(app, &edit, Picture::Poster);
    if store.feature(FeatureType::Banners) {
        load_image(app, &edit, Picture::Banner);
    }
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

/// Puts the age ratings in the form, once loaded; the one chosen stays.
fn show_age_ratings(app: &Rc<App>, popup: &Rc<OpenPopup>) {
    let Stage::Ready(ratings) = app.store().age_ratings() else {
        return;
    };
    popup.update(app, |window| {
        let data = window.global::<SerieEditData>();
        data.set_age_ratings(options(ratings.iter().map(|rating| (rating.id, &rating.name))));
        data.set_show_age_rating(true);
    });
}

fn options<'a>(entries: impl Iterator<Item = (i64, &'a String)>) -> ModelRc<AgeOption> {
    model(
        entries
            .map(|(id, name)| AgeOption {
                id: to_ui(id),
                name: name.as_str().into(),
            })
            .collect(),
    )
}

impl Edit {
    /// What is wrong with the volumes typed, if they are edited.
    fn volumes_error(&self, app: &App) -> Option<&'static str> {
        self.volumes.as_ref()?;
        let volumes = app.window().global::<SerieEditData>().get_volumes();
        volumes_error(&volumes.iter().collect::<Vec<_>>())
    }

    /// The person role or relation type of a group of a field.
    fn group_key(&self, field: i32, group: i32) -> i64 {
        match field {
            PERSONS => ui_index(group)
                .and_then(|group| self.roles.borrow().get(group).map(|role| role.0))
                .unwrap_or(-1),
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
                let color = Color::from_argb_encoded(tag.color_argb.cast_unsigned());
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
        RELATIONS => (0_i64..)
            .zip(RELATION_TYPES)
            .map(|(key, _)| (key, String::new()))
            .collect(),
        _ => vec![(0, String::new())],
    };
    let pick = |(id, name, color): &(i64, String, Color)| Pick {
        id: to_ui(*id),
        name: name.as_str().into(),
        color: *color,
    };
    keys.iter()
        .enumerate()
        .map(|(index, (key, label))| {
            let chosen = edit.draft.borrow().chosen(field, *key);
            let queries = edit.queries.borrow();
            let query = queries.get(&(field, to_ui(index))).map_or("", String::as_str);
            PickGroup {
                label: label.as_str().into(),
                relation: if field == RELATIONS { to_ui(*key) } else { -1 },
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

/// The series whose inverse is to be asked: newly related with a type that has several. The server gives the others
/// their inverse as it saves the serie.
fn to_ask(before: &[SerieRelationDto], after: &[SerieRelationDto]) -> Vec<i64> {
    after
        .iter()
        .filter(|relation| relation.relation_type.inverses().len() > 1)
        .filter(|relation| {
            !before.iter().any(|known| {
                known.related_serie_id == relation.related_serie_id && known.relation_type == relation.relation_type
            })
        })
        .map(|relation| relation.related_serie_id)
        .collect()
}

/// `relations` with this one in place of any other to the same serie.
fn with_relation(relations: &[SerieRelationDto], relation: SerieRelationDto) -> Vec<SerieRelationDto> {
    relations
        .iter()
        .filter(|known| known.related_serie_id != relation.related_serie_id)
        .chain([&relation])
        .cloned()
        .collect()
}

/// Only the relations are sent back, so a concurrent edit of the rest of the target survives.
async fn answer_inverses(
    api: &Arc<ManaxApi>,
    serie_id: i64,
    answers: &[(i64, SerieRelationType)],
) -> Result<(), ApiError> {
    for &(target, relation_type) in answers {
        let relations = api.serie(target).await?.relations;
        let inverse = SerieRelationDto {
            related_serie_id: serie_id,
            relation_type,
        };
        api.set_serie_relations(target, &with_relation(&relations, inverse))
            .await?;
    }
    Ok(())
}

struct Work {
    serie_id: i64,
    serie: SerieUpdateDto,
    volumes: Option<SerieVolumesEditDto>,
}

impl Work {
    /// Can be tried again after a failure: only the volumes, last, cannot be sent twice, and they are all or nothing.
    async fn save(self, api: &Arc<ManaxApi>) -> Result<(), ApiError> {
        api.update_serie(self.serie_id, &self.serie).await?;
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
    *edit.ambiguous.borrow_mut() = match data.get_show_related() {
        true => to_ask(&edit.relations_before, &serie.relations),
        false => Vec::new(),
    };
    let volumes = edit
        .volumes
        .as_ref()
        .map(|original| volumes_edit(original, &data.get_volumes().iter().collect::<Vec<_>>()));
    Work {
        serie_id: edit.serie_id,
        serie,
        volumes,
    }
}

/// What the serie just saved is for each of these, when it can be several things.
struct InverseForm {
    title: String,
    targets: Vec<i64>,
}

impl Form for InverseForm {
    type Value = Vec<(i64, SerieRelationType)>;

    fn fill(&self, app: &Rc<App>) {
        let title = |id| app.store().serie(id).map(|serie| serie.title.as_str().into());
        let rows = self.targets.iter().map(|&id| InverseRow {
            title: title(id).unwrap_or_default(),
            choice: -1,
        });
        let window = app.window();
        let data = window.global::<SerieEditData>();
        data.set_serie_title(self.title.as_str().into());
        data.set_inverses(model(rows.collect()));
    }

    /// Those left without an answer are not sent.
    fn read(&self, app: &Rc<App>) -> Option<Vec<(i64, SerieRelationType)>> {
        let rows = app.window().global::<SerieEditData>().get_inverses();
        let answers = self.targets.iter().zip(rows.iter());
        Some(
            answers
                .filter_map(|(&target, row)| Some((target, *RELATION_TYPES.get(usize::try_from(row.choice).ok()?)?)))
                .collect(),
        )
    }
}

/// Asks for the inverses that are not unique.
fn ask_inverses(app: &Rc<App>, edit: &Rc<Edit>) {
    let targets = edit.ambiguous.take();
    if targets.is_empty() {
        return;
    }
    let serie_id = edit.serie_id;
    let form = InverseForm {
        title: edit.title.clone(),
        targets,
    };
    let popup = Popup::new(PopupKind::Inverse, form, move |api, answers| async move {
        answer_inverses(&api, serie_id, &answers).await
    });
    popup::open(app, popup);
}

#[derive(Clone, Copy, PartialEq)]
enum Picture {
    Poster,
    Banner,
}

fn load_image(app: &Rc<App>, edit: &Rc<Edit>, picture: Picture) {
    let (wanted, decode) = match picture {
        Picture::Poster => (artwork::Picture::Poster(edit.serie_id), Decode::cover(app, POSTER)),
        Picture::Banner => {
            let scale = app.window().window().scale_factor();
            let width = (BANNER_WIDTH * scale) as u32;
            (artwork::Picture::Banner(edit.serie_id), Decode::Width(width))
        }
    };
    let edit = Rc::downgrade(edit);
    let weak = Rc::downgrade(app);
    artwork::fetch(app, wanted, decode, Arc::default(), move |fetched| {
        // Closed or replaced meanwhile.
        let Some(app) = weak.upgrade().filter(|app| is_current(app, &edit)) else {
            return;
        };
        if let Fetched::Loaded(image) = fetched {
            let window = app.window();
            let data = window.global::<SerieEditData>();
            match picture {
                Picture::Poster => data.set_poster(image),
                Picture::Banner => data.set_banner(image),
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
    let Some(session) = app.session() else { return };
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
            let call = |api: Arc<ManaxApi>| async move {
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
            };
            let Some(result) = session.ask(call).await else { return };
            match result {
                Ok(()) => {
                    tracing::info!(serie = serie_id, "image replaced");
                    if is_current(&app, &weak) {
                        load_image(&app, &edit, picture);
                    }
                }
                Err(failure) => error = Some(session.failed(&failure)),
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
    fn only_a_new_main_story_has_its_inverse_asked() {
        let before = [relation(2, Sequel), relation(3, MainStory), relation(5, Prequel)];
        let after = [
            relation(2, MainStory),
            relation(3, MainStory),
            relation(4, SideStory),
            relation(6, MainStory),
        ];
        assert_eq!(to_ask(&before, &after), [2, 6]);
    }

    #[test]
    fn the_other_serie_keeps_its_other_relations() {
        let target = [relation(1, Prequel), relation(9, Sequel)];
        let result = with_relation(&target, relation(1, SpinOff));
        assert_eq!(pairs(&result), [(9, Sequel), (1, SpinOff)]);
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
