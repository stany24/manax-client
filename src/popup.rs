//! The popup over the window, as C#'s confirm and cancel popups: the edit forms and delete confirmations. One at a
//! time; it stays open, with the error, when the server refuses.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::person::PersonUpdateDto;
use slint::{Color, ComponentHandle, ModelRc};

use crate::app::App;
use crate::runtime::background;
use crate::{AppWindow, PopupData, PopupKind};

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
}

pub type Call = Pin<Box<dyn Future<Output = Result<(), ApiError>> + Send>>;

type Done = Box<dyn Fn(&Rc<App>)>;

pub struct Popup {
    kind: PopupKind,
    submit: Box<dyn Fn(Arc<ManaxApi>, Form) -> Call>,
    done: Option<Done>,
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
        }
    }

    /// Runs after the call succeeded.
    pub fn then(mut self, done: impl Fn(&Rc<App>) + 'static) -> Self {
        self.done = Some(Box::new(done));
        self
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
    data.on_confirm(on(confirm));
    data.on_cancel(on(close));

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
    data.set_show_age_rating(false);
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
    }
}

/// Whether the server would take these fields.
fn is_valid(kind: PopupKind, form: &Form) -> bool {
    match kind {
        PopupKind::Tag | PopupKind::Role => !form.name.is_empty(),
        PopupKind::Person => PersonUpdateDto {
            first_name: form.first_name.clone(),
            last_name: form.last_name.clone(),
            pseudonym: form.pseudonym.clone(),
            description: String::new(),
        }
        .is_valid(),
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
    data.set_valid(color_ok && is_valid(kind, &read(app)));
}

fn confirm(app: &Rc<App>) {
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
        assert!(is_valid(PopupKind::DeleteTag, &Form::default()));
    }
}
