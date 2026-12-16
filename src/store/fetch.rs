//! The loop that fetches a [`Load`](super::Load) until it is settled.

use std::future::Future;

use manax_library::api::ApiError;

use super::resource::Finish;

/// How a fetch ended.
#[derive(Debug)]
pub enum Outcome {
    Done,
    Failed(ApiError),
    Dropped,
}

/// Fetches until `finish` says it is done; `None` from `finish` means the result is no longer wanted.
pub async fn drive<V, F>(
    fetch: impl Fn() -> F,
    mut finish: impl FnMut(Result<V, ApiError>) -> Option<Finish>,
) -> Outcome
where
    F: Future<Output = Result<V, ApiError>>,
{
    loop {
        return match finish(fetch().await) {
            Some(Finish::Again) => continue,
            Some(Finish::Done) => Outcome::Done,
            Some(Finish::Failed(error)) => Outcome::Failed(error),
            Some(Finish::Dropped) | None => Outcome::Dropped,
        };
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::future;

    use manax_library::api::ApiError;

    use super::{Outcome, drive};
    use crate::store::Load;

    /// Drives `load` with the scripted results; `during` runs on it while each one is fetched. Returns how many were.
    fn run(
        load: &RefCell<Load<i32>>,
        results: impl IntoIterator<Item = Result<i32, ApiError>>,
        during: impl Fn(&mut Load<i32>),
    ) -> (Outcome, usize) {
        let results = RefCell::new(results.into_iter().collect::<VecDeque<_>>());
        let fetched = Cell::new(0);
        let fetch = || {
            fetched.set(fetched.get() + 1);
            during(&mut load.borrow_mut());
            future::ready(results.borrow_mut().pop_front().expect("one fetch too many"))
        };
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let outcome = runtime.block_on(drive(fetch, |result| Some(load.borrow_mut().finish(result))));
        (outcome, fetched.get())
    }

    fn loading(mut load: Load<i32>, reload: bool) -> RefCell<Load<i32>> {
        assert!(load.start(reload));
        RefCell::new(load)
    }

    #[test]
    fn a_reload_asked_during_the_fetch_fetches_again() {
        let load = loading(Load::default(), false);
        let asked = Cell::new(false);
        let (outcome, fetched) = run(&load, [Ok(1), Ok(2)], |load| {
            if !asked.replace(true) {
                load.start(true);
            }
        });
        assert!(matches!(outcome, Outcome::Done));
        assert_eq!(fetched, 2);
        assert_eq!(load.borrow().value(), Some(&2));
    }

    #[test]
    fn a_failed_reload_keeps_the_value() {
        let load = loading(Load::loaded(1), true);
        let (outcome, _) = run(&load, [Err(ApiError::Timeout)], |_| {});
        assert!(matches!(outcome, Outcome::Failed(ApiError::Timeout)));
        assert_eq!(load.borrow().value(), Some(&1));
    }

    #[test]
    fn a_result_no_longer_wanted_is_not_fetched_again() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let fetched = Cell::new(0);
        let fetch = || {
            fetched.set(fetched.get() + 1);
            future::ready(Ok(1))
        };
        let outcome = runtime.block_on(drive(fetch, |_| None));
        assert!(matches!(outcome, Outcome::Dropped));
        assert_eq!(fetched.get(), 1);
    }

    #[test]
    fn a_load_forgotten_during_the_fetch_is_dropped() {
        let load = loading(Load::default(), false);
        let (outcome, fetched) = run(&load, [Ok(1)], |load| *load = load.take_value());
        assert!(matches!(outcome, Outcome::Dropped));
        assert_eq!(fetched, 1);
        assert!(load.borrow().value().is_none());
    }
}
