//! Where one thing loaded from the server stands, without the loading itself.

/// A value of the server: loaded once, then patched by events or loaded again.
pub struct Load<T> {
    value: Option<T>,
    flight: Flight,
}

#[derive(Default, PartialEq, Eq)]
enum Flight {
    #[default]
    Idle,
    Loading,
    /// Told to reload while loading: the load in flight may predate the change.
    Stale,
    /// The last load failed; asking again tries again.
    Failed,
}

/// What a load that ended leads to.
#[derive(Debug, PartialEq, Eq)]
pub enum Finish<E> {
    Done,
    /// The value was asked again meanwhile: fetch once more.
    Again,
    Failed(E),
    /// Nothing was waiting for it: it was forgotten meanwhile.
    Dropped,
}

impl<T> Default for Load<T> {
    fn default() -> Self {
        Self {
            value: None,
            flight: Flight::Idle,
        }
    }
}

impl<T> Load<T> {
    pub fn value(&self) -> Option<&T> {
        self.value.as_ref()
    }

    pub fn value_mut(&mut self) -> Option<&mut T> {
        self.value.as_mut()
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.flight, Flight::Loading | Flight::Stale)
    }

    /// The value is there, or could not be had.
    pub fn is_settled(&self) -> bool {
        self.value.is_some() || self.flight == Flight::Failed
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

    /// Takes what was fetched. A failure keeps the value there was.
    pub fn finish<E>(&mut self, result: Result<T, E>) -> Finish<E> {
        if !self.is_loading() {
            return Finish::Dropped;
        }
        let stale = self.flight == Flight::Stale;
        let failure = match result {
            Ok(value) => {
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
                self.flight = Flight::Failed;
                Finish::Failed(error)
            }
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
        }
    }

    #[cfg(test)]
    pub fn loaded(value: T) -> Self {
        Self {
            value: Some(value),
            flight: Flight::Idle,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Finish, Load};

    #[test]
    fn asking_twice_loads_once() {
        let mut load = Load::<i32>::default();
        assert!(load.start(false));
        assert!(!load.start(false));
        assert_eq!(load.finish::<()>(Ok(1)), Finish::Done);
        assert!(!load.start(false));
        assert_eq!(load.value(), Some(&1));
    }

    #[test]
    fn a_reload_while_loading_fetches_again() {
        let mut load = Load::<i32>::default();
        load.start(false);
        assert!(!load.start(true));
        assert_eq!(load.finish::<()>(Ok(1)), Finish::Again);
        assert!(load.is_loading());
        assert_eq!(load.finish::<()>(Ok(2)), Finish::Done);
        assert_eq!(load.value(), Some(&2));
    }

    #[test]
    fn a_stale_failure_fetches_again() {
        let mut load = Load::<i32>::default();
        load.start(false);
        load.start(true);
        assert_eq!(load.finish(Err("down")), Finish::Again);
    }

    #[test]
    fn a_failure_is_settled_and_retried() {
        let mut load = Load::<i32>::default();
        load.start(false);
        assert!(!load.is_settled());
        assert_eq!(load.finish(Err("down")), Finish::Failed("down"));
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
        assert_eq!(load.finish(Err("down")), Finish::Failed("down"));
        assert_eq!(load.value(), Some(&1));
    }

    #[test]
    fn a_load_not_awaited_is_dropped() {
        let mut load = Load::<i32>::default();
        assert_eq!(load.finish::<()>(Ok(1)), Finish::Dropped);
        assert!(load.value().is_none());
    }
}
