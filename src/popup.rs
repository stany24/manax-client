//! The popup over the window, as C#'s confirm and cancel popups: the edit forms and delete confirmations. One at a
//! time; it stays open, with the error, when the server refuses.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::PersonUpdateDto;
use manax_library::dto::user_category::MAX_NAME_LENGTH;
use slint::{Color, ComponentHandle, Model, ModelRc, VecModel};

use crate::app::App;
use crate::runtime::background;
use crate::serie_edit;
use crate::{AgeOption, AppWindow, PermissionRow, PopupData, PopupKind};

/// The fields of the forms; each kind uses some.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Form {
    pub name: String,
    pub color_argb: i32,
    pub age_rating_id: Option<i64>,
    pub first_name: String,
    pub last_name: String,
    pub pseudonym: String,
    pub description: String,
    pub password: String,
    /// The value of an age rating, as typed.
    pub value: String,
    /// A `UserRole` number.
    pub role: i32,
    /// The codes of the permissions checked.
    pub permissions: Vec<i32>,
    /// The author picked among those of MangaUpdates.
    pub candidate: Option<usize>,
    /// The split chapters checked, by position.
    pub splits: Vec<usize>,
    /// The serie picked for an upload folder.
    pub serie: Option<i64>,
    /// The position of the problem picked to report an issue.
    pub problem: Option<usize>,
}

pub type Call = Pin<Box<dyn Future<Output = Result<(), ApiError>> + Send>>;

type Done = Box<dyn Fn(&Rc<App>)>;

pub struct Popup {
    kind: PopupKind,
    submit: Box<dyn Fn(Arc<ManaxApi>, Form) -> Call>,
    done: Option<Done>,
    search: Option<Done>,
    /// The user a user form edits.
    user: Option<i64>,
}

impl Popup {
    /// `submit` makes the call of the confirm button from the fields, trimmed.
    pub fn new<F>(kind: PopupKind, submit: impl Fn(Arc<ManaxApi>, Form) -> F + 'static) -> Self
    where
        F: Future<Output = Result<(), ApiError>> + Send + 'static,
    {
        Self {
            kind,
            submit: Box::new(move |api, form| Box::pin(submit(api, form))),
            done: None,
            search: None,
            user: None,
        }
    }

    /// Runs after the call succeeded.
    pub fn then(mut self, done: impl Fn(&Rc<App>) + 'static) -> Self {
        self.done = Some(Box::new(done));
        self
    }

    /// Runs when the search of the popup changes.
    pub fn on_search(mut self, search: impl Fn(&Rc<App>) + 'static) -> Self {
        self.search = Some(Box::new(search));
        self
    }

    pub fn for_user(mut self, id: i64) -> Self {
        self.user = Some(id);
        self
    }

    pub fn user(&self) -> Option<i64> {
        self.user
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<PopupData>();
    let on = |work: fn(&Rc<App>)| {
        let weak = Rc::downgrade(app);
        move || {
            if let Some(app) = weak.upgrade() {
                work(&app);
            }
        }
    };
    data.on_edited(on(validate));
    data.on_hex_edited(on(|app| {
        let window = app.window();
        let data = window.global::<PopupData>();
        if let Some(color) = parse_color(&data.get_hex(), data.get_color().alpha()) {
            data.set_color(color);
        }
        validate(app);
    }));
    data.on_confirm(on(|app| confirm(app, None)));
    data.on_cancel(on(close));
    data.on_search_edited(on(|app| {
        search(app);
        validate(app);
    }));

    let weak = Rc::downgrade(app);
    data.on_pick_color(move |picked| {
        let Some(app) = weak.upgrade() else { return };
        let window = app.window();
        let data = window.global::<PopupData>();
        let color = Color::from_argb_u8(data.get_color().alpha(), picked.red(), picked.green(), picked.blue());
        data.set_color(color);
        data.set_hex(hex(color).into());
        validate(&app);
    });
}

/// Shows the popup with these fields, in place of any other.
pub fn open(app: &Rc<App>, popup: Popup, form: Form) -> Rc<Popup> {
    close(app);
    let popup = Rc::new(popup);
    let window = app.window();
    let data = window.global::<PopupData>();
    let color = Color::from_argb_encoded(form.color_argb as u32);
    data.set_name(form.name.as_str().into());
    data.set_color(color);
    data.set_hex(hex(color).into());
    data.set_first_name(form.first_name.as_str().into());
    data.set_last_name(form.last_name.as_str().into());
    data.set_pseudonym(form.pseudonym.as_str().into());
    data.set_description(form.description.as_str().into());
    data.set_age_rating(form.age_rating_id.map_or(-1, |id| id as i32));
    data.set_age_ratings(ModelRc::default());
    data.set_problems(ModelRc::default());
    data.set_problem(-1);
    data.set_show_age_rating(false);
    data.set_move_above(Default::default());
    data.set_move_below(Default::default());
    data.set_password(form.password.as_str().into());
    data.set_role(form.role);
    data.set_roles(ModelRc::default());
    data.set_new_password(Default::default());
    data.set_can_reset(false);
    data.set_can_edit_permissions(false);
    data.set_permissions_loaded(false);
    data.set_read_permissions(ModelRc::default());
    data.set_write_permissions(ModelRc::default());
    data.set_delete_permissions(ModelRc::default());
    data.set_other_permissions(ModelRc::default());
    data.set_value(form.value.as_str().into());
    data.set_candidate(form.candidate.map_or(-1, |index| index as i32));
    data.set_candidates(ModelRc::default());
    data.set_preview(0);
    data.set_folder(Default::default());
    data.set_splits(ModelRc::default());
    data.set_search(Default::default());
    data.set_options(ModelRc::default());
    data.set_picked(-1);
    data.set_current(Default::default());
    data.set_refusal(Default::default());
    data.set_busy(false);
    data.set_error(Default::default());
    *app.popup.borrow_mut() = Some(popup.clone());
    tracing::info!(popup = ?popup.kind, "popup opened");
    data.set_kind(popup.kind);
    validate(app);
    popup
}

pub fn is_open(app: &App, popup: &Rc<Popup>) -> bool {
    app.popup.borrow().as_ref().is_some_and(|open| Rc::ptr_eq(open, popup))
}

pub fn close(app: &Rc<App>) {
    let Some(popup) = app.popup.borrow_mut().take() else {
        return;
    };
    tracing::info!(popup = ?popup.kind, "popup closed");
    app.window().global::<PopupData>().set_kind(PopupKind::None);
}

fn read(app: &App) -> Form {
    let window = app.window();
    let data = window.global::<PopupData>();
    let trimmed = |text: slint::SharedString| text.trim().to_owned();
    Form {
        name: trimmed(data.get_name()),
        color_argb: data.get_color().as_argb_encoded() as i32,
        age_rating_id: Some(i64::from(data.get_age_rating())).filter(|id| *id >= 0),
        first_name: trimmed(data.get_first_name()),
        last_name: trimmed(data.get_last_name()),
        pseudonym: trimmed(data.get_pseudonym()),
        description: trimmed(data.get_description()),
        password: trimmed(data.get_password()),
        value: trimmed(data.get_value()),
        candidate: usize::try_from(data.get_candidate()).ok(),
        problem: usize::try_from(data.get_problem()).ok(),
        serie: Some(i64::from(data.get_picked())).filter(|id| *id >= 0),
        role: data.get_role(),
        splits: data
            .get_splits()
            .iter()
            .enumerate()
            .filter(|(_, split)| split.checked)
            .map(|(index, _)| index)
            .collect(),
        permissions: [
            data.get_read_permissions(),
            data.get_write_permissions(),
            data.get_delete_permissions(),
            data.get_other_permissions(),
        ]
        .iter()
        .flat_map(|rows| rows.iter())
        .filter(|row| row.checked)
        .map(|row| row.code)
        .collect(),
    }
}

/// Whether the server would take these fields.
fn is_valid(kind: PopupKind, form: &Form) -> bool {
    match kind {
        PopupKind::Tag | PopupKind::Role | PopupKind::Library | PopupKind::SavePoint => !form.name.is_empty(),
        PopupKind::Rank => !form.name.is_empty() && form.value.parse::<i32>().is_ok(),
        PopupKind::Category => !form.name.is_empty() && form.name.chars().count() <= MAX_NAME_LENGTH,
        // A new category is optional there.
        PopupKind::SerieCategories => form.name.chars().count() <= MAX_NAME_LENGTH,
        PopupKind::ChooseRank | PopupKind::DeleteRank => form.problem.is_some(),
        PopupKind::AgeRating => !form.name.is_empty() && form.value.parse::<i32>().is_ok_and(|value| value >= 0),
        PopupKind::Person => PersonUpdateDto {
            first_name: form.first_name.clone(),
            last_name: form.last_name.clone(),
            pseudonym: form.pseudonym.clone(),
            description: String::new(),
        }
        .is_valid(),
        PopupKind::NewUser => !form.name.is_empty() && !form.password.is_empty(),
        PopupKind::User => !form.name.is_empty(),
        PopupKind::PickAuthor => form.candidate.is_some(),
        PopupKind::MergeChapters => !form.splits.is_empty(),
        PopupKind::PickSerie => form.serie.is_some(),
        PopupKind::ReportChapterIssue | PopupKind::ReportSerieIssue => form.problem.is_some(),
        _ => true,
    }
}

fn validate(app: &Rc<App>) {
    let Some(kind) = app.popup.borrow().as_ref().map(|popup| popup.kind) else {
        return;
    };
    let window = app.window();
    let data = window.global::<PopupData>();
    // A color typed halfway is not saved.
    let color_ok = kind != PopupKind::Tag || parse_color(&data.get_hex(), 0xff).is_some();
    let form = read(app);
    // A new user gets a rating when one can be chosen; permissions not loaded would all be removed.
    let ready = match kind {
        PopupKind::NewUser => !data.get_show_age_rating() || form.age_rating_id.is_some(),
        PopupKind::Serie => serie_edit::check(app),
        PopupKind::Permissions => data.get_permissions_loaded(),
        PopupKind::ReplaceChapter => data.get_preview() == 1,
        // A refused deletion is not asked for; one that could not be checked is.
        PopupKind::DeleteSavePoint => match data.get_preview() {
            1 => data.get_refusal().is_empty(),
            preview => preview == 2,
        },
        _ => true,
    };
    data.set_valid(color_ok && ready && is_valid(kind, &form));
}

/// Runs the search of the open popup.
pub fn search(app: &Rc<App>) {
    let popup = app.popup.borrow().clone();
    if let Some(search) = popup.as_ref().and_then(|popup| popup.search.as_ref()) {
        search(app);
    }
}

/// Checks the form again, after what it needs was loaded.
pub fn revalidate(app: &Rc<App>) {
    validate(app);
}

/// Sends the form; `then` also runs once the server took it.
pub fn confirm(app: &Rc<App>, then: Option<fn(&Rc<App>, i64)>) {
    let Some(popup) = app.popup.borrow().clone() else {
        return;
    };
    let window = app.window();
    let data = window.global::<PopupData>();
    validate(app);
    if data.get_busy() || !data.get_valid() {
        return;
    }
    let Some(api) = app.api() else { return };
    let call = (popup.submit)(api, read(app));
    data.set_busy(true);
    data.set_error(Default::default());
    let app = app.clone();
    App::spawn(async move {
        match background(call).await {
            Ok(()) => {
                if is_open(&app, &popup) {
                    close(&app);
                }
                if let Some(done) = &popup.done {
                    done(&app);
                }
                if let (Some(then), Some(user)) = (then, popup.user) {
                    then(&app, user);
                }
            }
            Err(error) => {
                let key = app.failed(&error);
                if is_open(&app, &popup) {
                    let window = app.window();
                    let data = window.global::<PopupData>();
                    data.set_busy(false);
                    data.set_error(key.into());
                }
            }
        }
    });
}

/// Offers the age ratings in the popup, as C#: with the feature on, to those who may read them. `select_first` picks
/// the lowest when none is chosen. Returns whether they are offered.
pub fn offer_age_ratings(app: &Rc<App>, popup: &Rc<Popup>, select_first: bool) -> bool {
    if !app.store().feature(FeatureType::AgeRating) || !app.store().can(Permission::ReadAgeRatings) {
        return false;
    }
    let Some(api) = app.api() else { return false };
    let app = app.clone();
    let popup = popup.clone();
    App::spawn(async move {
        match background(async move { api.age_ratings().await }).await {
            Ok(mut ratings) => {
                if !is_open(&app, &popup) {
                    return;
                }
                ratings.sort_by_key(|rating| (rating.value, rating.id));
                let options: Vec<AgeOption> = ratings
                    .iter()
                    .map(|rating| AgeOption {
                        id: rating.id as i32,
                        name: rating.name.as_str().into(),
                    })
                    .collect();
                let window = app.window();
                let data = window.global::<PopupData>();
                if select_first && data.get_age_rating() < 0 {
                    data.set_age_rating(options.first().map_or(-1, |option| option.id));
                }
                data.set_age_ratings(ModelRc::from(Rc::new(VecModel::from(options))));
                data.set_show_age_rating(true);
                validate(&app);
            }
            Err(error) => {
                app.failed(&error);
            }
        }
    });
    true
}

/// A column of the permission editor.
pub fn permission_rows(permissions: impl Iterator<Item = (Permission, bool)>) -> ModelRc<PermissionRow> {
    let rows: Vec<PermissionRow> = permissions
        .map(|(permission, checked)| PermissionRow {
            code: permission as i32,
            checked,
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(rows)))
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

#[cfg(test)]
mod tests {
    use super::{Form, hex, is_valid, parse_color};
    use crate::PopupKind;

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
    fn a_person_needs_one_name_and_a_tag_or_role_its_name() {
        let pseudonym = Form {
            pseudonym: "ONE".into(),
            ..Form::default()
        };
        assert!(is_valid(PopupKind::Person, &pseudonym));
        assert!(!is_valid(PopupKind::Person, &Form::default()));
        assert!(!is_valid(PopupKind::Tag, &Form::default()));
        assert!(!is_valid(PopupKind::Role, &pseudonym));
        let rating = |value: &str| Form {
            name: "Teen".into(),
            value: value.into(),
            ..Form::default()
        };
        assert!(is_valid(PopupKind::AgeRating, &rating("0")));
        assert!(!is_valid(PopupKind::AgeRating, &rating("-1")));
        assert!(!is_valid(PopupKind::AgeRating, &rating("")));
        assert!(is_valid(PopupKind::DeleteTag, &Form::default()));
    }
}
