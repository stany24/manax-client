//! Where one thing loaded from the server stands, without the loading itself.

use manax_library::api::ApiError;

type Patch<T> = Box<dyn Fn(&mut T)>;

/// A value of the server: loaded once, then patched by events or loaded again.
pub struct Load<T> {
    value: Option<T>,
    flight: Flight,
    /// The patches made since the load in flight was asked: made again on its answer, which may predate them.
    missed: Vec<Patch<T>>,
}

#[derive(Default)]
enum Flight {
    #[default]
    Idle,
    Loading,
    /// Told to reload while loading: the load in flight may predate the change.
    Stale,
    /// The last load failed, with the key of its error; asking again tries again.
    Failed(String),
}

/// What there is to show of a `Load`.
#[derive(Debug, PartialEq, Eq)]
pub enum Stage<T> {
    Loading,
    /// The key of the error.
    Failed(String),
    Ready(T),
}

impl<T> Stage<T> {
    pub fn map<U>(self, map: impl FnOnce(T) -> U) -> Stage<U> {
        match self {
            Self::Loading => Stage::Loading,
            Self::Failed(key) => Stage::Failed(key),
            Self::Ready(value) => Stage::Ready(map(value)),
        }
    }

    /// Both: ready when the two are, failed as soon as one is (with the error of the first), else loading.
    pub fn and<U>(self, other: Stage<U>) -> Stage<(T, U)> {
        match (self, other) {
            (Self::Ready(one), Stage::Ready(two)) => Stage::Ready((one, two)),
            (Self::Failed(key), _) | (_, Stage::Failed(key)) => Stage::Failed(key),
            _ => Stage::Loading,
        }
    }

    /// A key of `Texts`: what `ready` says of the value, else why there is none.
    pub fn status(self, ready: impl FnOnce(T) -> &'static str) -> String {
        match self {
            Self::Loading => "Loading".to_owned(),
            Self::Failed(key) => key,
            Self::Ready(value) => ready(value).to_owned(),
        }
    }
}

/// What a load that ended leads to.
#[derive(Debug)]
pub enum Finish {
    Done,
    /// The value was asked again meanwhile: fetch once more.
    Again,
    Failed(ApiError),
    /// Nothing was waiting for it: it was forgotten meanwhile.
    Dropped,
}

impl<T> Default for Load<T> {
    fn default() -> Self {
        Self {
            value: None,
            flight: Flight::Idle,
            missed: Vec::new(),
        }
    }
}

impl<T> Load<T> {
    pub fn value(&self) -> Option<&T> {
        self.value.as_ref()
    }

    /// Makes a change the server already made (or will, for the user's own) to the value, if there is one. A load in
    /// flight may predate the change: its answer is patched too, rather than fetched again, as changes may keep coming.
    /// The only way to change a value, so that no change is lost to a load.
    pub fn patch(&mut self, patch: impl Fn(&mut T) + 'static) {
        if let Some(value) = &mut self.value {
            patch(value);
        }
        if self.is_loading() {
            self.missed.push(Box::new(patch));
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.flight, Flight::Loading | Flight::Stale)
    }

    /// The load in flight was overtaken: its answer is followed by another.
    pub fn is_stale(&self) -> bool {
        matches!(self.flight, Flight::Stale)
    }

    /// The value wins over the error of a reload that failed.
    pub fn stage(&self) -> Stage<&T> {
        match (&self.value, &self.flight) {
            (Some(value), _) => Stage::Ready(value),
            (None, Flight::Failed(key)) => Stage::Failed(key.clone()),
            (None, _) => Stage::Loading,
        }
    }

    /// The value is there, or could not be had.
    pub fn is_settled(&self) -> bool {
        self.value.is_some() || matches!(self.flight, Flight::Failed(_))
    }

    /// Whether to fetch now: the value is missing, or with `reload` it is there and no longer what the server holds. A
    /// reload asked while loading is remembered.
    pub fn start(&mut self, reload: bool) -> bool {
        if self.is_loading() {
            if reload {
                self.flight = Flight::Stale;
            }
            return false;
        }
        if self.value.is_some() != reload {
            return false;
        }
        self.flight = Flight::Loading;
        true
    }

    /// Whether to fetch now, whatever there is: a load in flight is followed by another.
    pub fn refresh(&mut self) -> bool {
        self.start(self.value.is_some() || self.is_loading())
    }

    /// The server's value changed: a load in flight may predate that, so it is followed by another. Returns whether there
    /// was one; without it, nothing is asked yet.
    pub fn overtake(&mut self) -> bool {
        let loading = self.is_loading();
        if loading {
            self.start(true);
        }
        loading
    }

    /// Takes what was fetched. A failure keeps the value there was.
    pub fn finish(&mut self, result: Result<T, ApiError>) -> Finish {
        if !self.is_loading() {
            return Finish::Dropped;
        }
        let stale = matches!(self.flight, Flight::Stale);
        let missed = std::mem::take(&mut self.missed);
        let failure = match result {
            Ok(mut value) => {
                for patch in missed {
                    patch(&mut value);
                }
                self.value = Some(value);
                None
            }
            Err(error) => Some(error),
        };
        if stale {
            self.flight = Flight::Loading;
            return Finish::Again;
        }
        match failure {
            None => {
                self.flight = Flight::Idle;
                Finish::Done
            }
            Some(error) => {
                self.flight = Flight::Failed(error.key());
                Finish::Failed(error)
            }
        }
    }

    /// Replaces the value there is with what the user typed, not sent yet: a load in flight still wins.
    pub fn draft(&mut self, draft: impl FnOnce(&T) -> T) {
        if let Some(value) = &mut self.value {
            *value = draft(value);
        }
    }

    /// Ends the load in flight, if any, with the key of an error that came some other way than through `finish`.
    pub fn fail(&mut self, key: &str) {
        if self.is_loading() {
            self.missed.clear();
            self.flight = Flight::Failed(key.to_owned());
        }
    }

    /// Drops the value; a load in flight still brings one.
    pub fn forget(&mut self) {
        self.value = None;
    }

    /// Keeps the value only, for caches that drop every load in flight.
    pub fn take_value(&mut self) -> Self {
        Self {
            value: self.value.take(),
            flight: Flight::Idle,
            missed: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn loaded(value: T) -> Self {
        Self {
            value: Some(value),
            flight: Flight::Idle,
            missed: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use manax_library::api::ApiError;

    use super::{Finish, Load, Stage};

    #[test]
    fn a_patch_made_during_a_load_is_made_again_on_its_answer() {
        let mut load = Load::<Vec<i32>>::default();
        load.patch(|items| items.push(0));
        load.start(false);
        load.patch(|items| items.push(1));
        load.patch(|items| items.retain(|item| *item != 5));
        assert!(load.value().is_none());
        assert!(matches!(load.finish(Ok(vec![4, 5])), Finish::Done));
        assert_eq!(load.value(), Some(&vec![4, 1]), "the one before the load comes with it");

        // A reload: the value there shows the patch at once, and its answer keeps it.
        load.start(true);
        load.patch(|items| items.push(2));
        assert_eq!(load.value(), Some(&vec![4, 1, 2]));
        load.finish(Ok(vec![4, 1]));
        assert_eq!(load.value(), Some(&vec![4, 1, 2]));

        load.start(true);
        load.finish(Ok(vec![4]));
        assert_eq!(load.value(), Some(&vec![4]), "made again once only");
    }

    #[test]
    fn a_patch_is_not_made_again_on_a_load_asked_after_it() {
        let mut load = Load::<Vec<i32>>::default();
        load.start(false);
        load.patch(|items| items.push(1));
        load.start(true);
        assert!(matches!(load.finish(Ok(vec![])), Finish::Again));
        assert_eq!(load.value(), Some(&vec![1]));
        load.finish(Ok(vec![1]));
        assert_eq!(load.value(), Some(&vec![1]));

        load.start(true);
        load.patch(|items| items.push(2));
        load.finish(Err(ApiError::Timeout));
        assert_eq!(load.value(), Some(&vec![1, 2]));
        load.start(true);
        load.finish(Ok(vec![1]));
        assert_eq!(load.value(), Some(&vec![1]));
    }

    #[test]
    fn two_stages_are_ready_together_and_fail_alone() {
        let failed = || Stage::<i32>::Failed("Timeout".to_owned());
        assert_eq!(Stage::Ready(1).and(Stage::Ready(2)), Stage::Ready((1, 2)));
        assert_eq!(Stage::Ready(1).and(Stage::<i32>::Loading), Stage::Loading);
        assert_eq!(Stage::<i32>::Loading.and(failed()), Stage::Failed("Timeout".to_owned()));
        assert_eq!(failed().and(Stage::Ready(1)), Stage::Failed("Timeout".to_owned()));
    }

    #[test]
    fn a_change_is_followed_by_another_load_only_during_one() {
        let mut load = Load::loaded(1);
        assert!(!load.overtake(), "left to a delayed refresh");
        assert!(!load.is_loading());

        assert!(load.refresh());
        assert!(load.overtake());
        assert!(matches!(load.finish(Ok(2)), Finish::Again));
        assert!(matches!(load.finish(Ok(3)), Finish::Done));
        assert_eq!(load.value(), Some(&3));
    }

    #[test]
    fn asking_twice_loads_once() {
        let mut load = Load::<i32>::default();
        assert!(load.start(false));
        assert!(!load.start(false));
        assert!(matches!(load.finish(Ok(1)), Finish::Done));
        assert!(!load.start(false));
        assert_eq!(load.value(), Some(&1));
    }

    #[test]
    fn a_reload_while_loading_fetches_again() {
        let mut load = Load::<i32>::default();
        load.start(false);
        assert!(!load.start(true));
        assert!(matches!(load.finish(Ok(1)), Finish::Again));
        assert!(load.is_loading());
        assert!(matches!(load.finish(Ok(2)), Finish::Done));
        assert_eq!(load.value(), Some(&2));
    }

    #[test]
    fn a_stale_failure_fetches_again() {
        let mut load = Load::<i32>::default();
        load.start(false);
        load.start(true);
        assert!(matches!(load.finish(Err(ApiError::Timeout)), Finish::Again));
    }

    #[test]
    fn a_failure_is_settled_and_retried() {
        let mut load = Load::<i32>::default();
        load.start(false);
        assert!(!load.is_settled());
        assert!(matches!(
            load.finish(Err(ApiError::Timeout)),
            Finish::Failed(ApiError::Timeout)
        ));
        assert!(load.is_settled() && load.value().is_none());
        assert!(load.start(false));
        assert!(!load.is_settled());
    }

    #[test]
    fn only_a_loaded_value_is_reloaded() {
        let mut load = Load::<i32>::default();
        assert!(!load.start(true));
        let mut load = Load::loaded(1);
        assert!(load.start(true));
        assert!(matches!(
            load.finish(Err(ApiError::Timeout)),
            Finish::Failed(ApiError::Timeout)
        ));
        assert_eq!(load.value(), Some(&1));
    }

    #[test]
    fn a_load_not_awaited_is_dropped() {
        let mut load = Load::<i32>::default();
        assert!(matches!(load.finish(Ok(1)), Finish::Dropped));
        assert!(load.value().is_none());
    }

    #[test]
    fn the_error_is_shown_until_asked_again() {
        let mut load = Load::<i32>::default();
        assert_eq!(load.stage(), Stage::Loading);
        load.start(false);
        load.finish(Err(ApiError::Timeout));
        assert_eq!(load.stage(), Stage::Failed("Timeout".to_owned()));
        load.start(false);
        assert_eq!(load.stage(), Stage::Loading);
        load.finish(Ok(1));
        assert_eq!(load.stage(), Stage::Ready(&1));
    }

    #[test]
    fn a_value_wins_over_the_error_of_its_reload() {
        let mut load = Load::loaded(1);
        load.start(true);
        load.finish(Err(ApiError::Timeout));
        assert_eq!(load.stage(), Stage::Ready(&1));
    }

    #[test]
    fn a_refresh_is_never_lost() {
        let mut load = Load::<i32>::default();
        assert!(load.refresh());
        assert!(!load.refresh());
        assert!(matches!(load.finish(Ok(1)), Finish::Again));
        assert!(matches!(load.finish(Ok(2)), Finish::Done));
        assert!(load.refresh());
    }
}
