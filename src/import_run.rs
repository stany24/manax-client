//! The lifecycle of a background import run, for the tab that drives it: whether a run is going, its generation and
//! cancel token, the channel its events come back on, the question waiting for the user, and the generation rule of
//! a one-off load bound to the tab. The auto upload is such a run too. A new import source implements [`Runner`] and handles the [`Update`]s of its
//! tab; it holds no generation, flag, channel or reset code of its own.
//!
//! The module knows nothing of Slint: [`ImportRun::start`] returns the future that hands the updates to the tab, which
//! spawns it on the UI thread.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{mpsc, oneshot};

use crate::runtime::{background, detach};

/// What a run does, on tokio. It reports through its [`Link`] and stops at its next check of `cancelled`.
pub trait Runner: Sized + Send + 'static {
    /// What the tab is told while the run goes on.
    type Event: Send + 'static;
    /// What the run asks the user, if it ever does (else `Infallible`).
    type Question: Send + 'static;
    /// What the user answers.
    type Answer: Send + 'static;
    type Failure: Send + 'static;

    fn run(
        self,
        events: Link<Self>,
        cancelled: Arc<AtomicBool>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send;
}

/// What comes back to the tab, on the UI thread.
pub enum Update<R: Runner> {
    Event(R::Event),
    /// Waits for [`ImportRun::answer`]; a cancel drops it.
    Question(R::Question),
    /// The last update of a run: `run` returned.
    Finished(Result<(), R::Failure>),
}

#[cfg(test)]
impl<R: Runner> std::fmt::Debug for Update<R>
where
    R::Event: std::fmt::Debug,
    R::Question: std::fmt::Debug,
    R::Failure: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Update::Event(event) => f.debug_tuple("Event").field(event).finish(),
            Update::Question(question) => f.debug_tuple("Question").field(question).finish(),
            Update::Finished(result) => f.debug_tuple("Finished").field(result).finish(),
        }
    }
}

#[cfg(test)]
impl<R: Runner> PartialEq for Update<R>
where
    R::Event: PartialEq,
    R::Question: PartialEq,
    R::Failure: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Update::Event(a), Update::Event(b)) => a == b,
            (Update::Question(a), Update::Question(b)) => a == b,
            (Update::Finished(a), Update::Finished(b)) => a == b,
            _ => false,
        }
    }
}

enum Message<R: Runner> {
    Event(R::Event),
    Question(R::Question, oneshot::Sender<R::Answer>),
    Finished(Result<(), R::Failure>),
}

/// The run's way to the tab.
pub struct Link<R: Runner> {
    messages: mpsc::UnboundedSender<Message<R>>,
}

impl<R: Runner> Clone for Link<R> {
    fn clone(&self) -> Self {
        Self {
            messages: self.messages.clone(),
        }
    }
}

impl<R: Runner> Link<R> {
    pub fn send(&self, event: R::Event) {
        // The tab may be gone: the run goes on.
        let _ = self.messages.send(Message::Event(event));
    }

    /// Asks the user. `None` once the run is cancelled (the question is dropped) or the tab is gone.
    pub async fn ask(&self, question: R::Question) -> Option<R::Answer> {
        let (reply, answer) = oneshot::channel();
        self.messages.send(Message::Question(question, reply)).ok()?;
        answer.await.ok()
    }
}

#[cfg(test)]
impl<R: Runner> Link<R> {
    /// A link whose events the test reads itself, for a runner tested without a tab.
    pub fn collecting() -> (Self, Collected<R>) {
        let (messages, received) = mpsc::unbounded_channel();
        (Self { messages }, Collected { received })
    }
}

/// What a [`Link::collecting`] link was sent.
#[cfg(test)]
pub struct Collected<R: Runner> {
    received: mpsc::UnboundedReceiver<Message<R>>,
}

#[cfg(test)]
impl<R: Runner> Collected<R> {
    /// The next question and where its answer goes; the events before it are dropped.
    pub async fn question(&mut self) -> Option<(R::Question, oneshot::Sender<R::Answer>)> {
        loop {
            if let Message::Question(question, reply) = self.received.recv().await? {
                return Some((question, reply));
            }
        }
    }

    /// The events sent so far (questions are not answered: see [`Self::question`]).
    pub fn events(&mut self) -> Vec<R::Event> {
        std::iter::from_fn(|| self.received.try_recv().ok())
            .filter_map(|message| match message {
                Message::Event(event) => Some(event),
                _ => None,
            })
            .collect()
    }
}

/// A run is already going.
#[derive(Debug, PartialEq, Eq)]
pub struct Busy;

struct Shared<R: Runner> {
    running: Cell<bool>,
    /// Counts the runs and loads: what comes back from an older one is dropped.
    generation: Cell<u64>,
    cancelled: RefCell<Arc<AtomicBool>>,
    reply: RefCell<Option<oneshot::Sender<R::Answer>>>,
}

/// The state of the runs of one tab, on the UI thread.
pub struct ImportRun<R: Runner> {
    shared: Rc<Shared<R>>,
}

impl<R: Runner> Default for ImportRun<R> {
    fn default() -> Self {
        Self {
            shared: Rc::new(Shared {
                running: Cell::new(false),
                generation: Cell::new(0),
                cancelled: RefCell::new(Arc::default()),
                reply: RefCell::new(None),
            }),
        }
    }
}

impl<R: Runner> ImportRun<R> {
    pub fn running(&self) -> bool {
        self.shared.running.get()
    }

    /// Starts `runner` on tokio. The returned future gives the tab its updates, then the result, one by one; the tab
    /// spawns it on the UI thread. Updates of a run that was reset meanwhile are dropped.
    pub fn start<S>(&self, runner: R, sink: S) -> Result<impl Future<Output = ()> + use<R, S>, Busy>
    where
        S: FnMut(Update<R>),
    {
        let shared = &self.shared;
        if shared.running.get() {
            return Err(Busy);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        *shared.cancelled.borrow_mut() = cancelled.clone();
        shared.reply.borrow_mut().take();
        shared.running.set(true);
        let generation = shared.generation.get() + 1;
        shared.generation.set(generation);
        let (messages, received) = mpsc::unbounded_channel();
        let link = Link {
            messages: messages.clone(),
        };
        detach(async move {
            let result = runner.run(link, cancelled).await;
            // The tab may be gone.
            let _ = messages.send(Message::Finished(result));
        });
        Ok(pump(shared.clone(), generation, received, sink))
    }

    /// Stops the run at its next check and drops the question waiting. The run still ends with its result.
    pub fn cancel(&self) {
        self.shared.cancelled.borrow().store(true, Ordering::Relaxed);
        self.shared.reply.borrow_mut().take();
    }

    /// Cancels and forgets the run, for the end of a session: nothing it sends afterwards reaches the tab.
    pub fn reset(&self) {
        self.cancel();
        self.shared.generation.set(self.shared.generation.get() + 1);
        self.shared.running.set(false);
    }

    /// Answers the question waiting. `false` when none waits (it was cancelled, or the run is over).
    pub fn answer(&self, answer: R::Answer) -> bool {
        let Some(reply) = self.shared.reply.borrow_mut().take() else {
            return false;
        };
        // The run may have stopped meanwhile.
        let _ = reply.send(answer);
        true
    }

    /// Runs a one-off load, bound to the tab like a run: starting another load or a run, or a reset, makes its
    /// result `None`. Meant for loads made while no run is going.
    pub fn load<F>(&self, work: F) -> impl Future<Output = Option<F::Output>> + use<R, F>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let shared = self.shared.clone();
        let generation = shared.generation.get() + 1;
        shared.generation.set(generation);
        async move {
            let result = background(work).await;
            (shared.generation.get() == generation).then_some(result)
        }
    }
}

async fn pump<R: Runner, S: FnMut(Update<R>)>(
    shared: Rc<Shared<R>>,
    generation: u64,
    mut received: mpsc::UnboundedReceiver<Message<R>>,
    mut sink: S,
) {
    while let Some(message) = received.recv().await {
        if shared.generation.get() != generation {
            return;
        }
        match message {
            Message::Event(event) => sink(Update::Event(event)),
            // Asked as the run was cancelled: dropped like the question that was waiting.
            Message::Question(..) if shared.cancelled.borrow().load(Ordering::Relaxed) => {}
            Message::Question(question, reply) => {
                *shared.reply.borrow_mut() = Some(reply);
                sink(Update::Question(question));
            }
            Message::Finished(result) => {
                shared.running.set(false);
                shared.reply.borrow_mut().take();
                sink(Update::Finished(result));
                return;
            }
        }
    }
    // The run panicked: it tells no result, and another may start.
    if shared.generation.get() == generation {
        shared.running.set(false);
        shared.reply.borrow_mut().take();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::runtime::Builder;

    use super::*;

    /// A stand-in runner: what it does is picked by its script.
    enum Script {
        /// Sends the events, then ends.
        Events(Vec<u32>),
        /// Sends 1, then waits for the gate, then sends 2.
        Gated(Arc<tokio::sync::Notify>),
        /// Sends 1, then waits for a cancel.
        UntilCancelled,
        /// Asks, then sends the answer as an event.
        Asks,
        Panics,
    }

    #[derive(Debug, PartialEq)]
    enum Failed {
        Cancelled,
    }

    impl Runner for Script {
        type Event = u32;
        type Question = &'static str;
        type Answer = u32;
        type Failure = Failed;

        async fn run(self, events: Link<Self>, cancelled: Arc<AtomicBool>) -> Result<(), Failed> {
            match self {
                Script::Events(list) => list.into_iter().for_each(|event| events.send(event)),
                Script::Gated(gate) => {
                    events.send(1);
                    gate.notified().await;
                    events.send(2);
                }
                Script::UntilCancelled => {
                    events.send(1);
                    while !cancelled.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    return Err(Failed::Cancelled);
                }
                Script::Asks => {
                    let answer = events.ask("which?").await.ok_or(Failed::Cancelled)?;
                    events.send(answer);
                }
                Script::Panics => panic!("as a bug would"),
            }
            Ok(())
        }
    }

    type Seen = Rc<RefCell<Vec<Update<Script>>>>;

    fn block_on(future: impl Future<Output = ()>) {
        Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future);
    }

    /// Starts `script`, calling `react` on each update after it was recorded.
    fn run_with(run: &Rc<ImportRun<Script>>, script: Script, react: impl Fn(&Update<Script>) + 'static) -> Seen {
        let seen = Seen::default();
        let sink = {
            let seen = seen.clone();
            move |update: Update<Script>| {
                react(&update);
                seen.borrow_mut().push(update);
            }
        };
        block_on(run.start(script, sink).expect("not running"));
        seen
    }

    fn run() -> Rc<ImportRun<Script>> {
        Rc::new(ImportRun::default())
    }

    #[test]
    fn events_reach_the_tab_in_order_then_the_result() {
        let run = run();
        let seen = run_with(&run, Script::Events(vec![1, 2, 3]), |_| {});
        assert_eq!(
            *seen.borrow(),
            vec![
                Update::Event(1),
                Update::Event(2),
                Update::Event(3),
                Update::Finished(Ok(()))
            ]
        );
        assert!(!run.running());
    }

    #[test]
    fn a_second_start_while_running_is_refused() {
        let run = run();
        let first = run.start(Script::Events(vec![1]), |_| {}).expect("first start");
        assert!(run.running());
        assert!(run.start(Script::Events(vec![2]), |_| {}).err() == Some(Busy));
        block_on(first);
        assert!(!run.running());
        assert!(run.start(Script::Events(vec![3]), |_| {}).is_ok());
    }

    #[test]
    fn cancel_stops_the_runner_at_its_next_check() {
        let run = run();
        let seen = run_with(&run, Script::UntilCancelled, {
            let run = run.clone();
            move |update| {
                if *update == Update::Event(1) {
                    run.cancel();
                }
            }
        });
        assert_eq!(
            *seen.borrow(),
            vec![Update::Event(1), Update::Finished(Err(Failed::Cancelled))]
        );
        assert!(!run.running());
    }

    #[test]
    fn a_reset_during_a_run_drops_what_comes_after() {
        let run = run();
        let gate = Arc::new(tokio::sync::Notify::new());
        // The permit is stored: the runner passes the gate as soon as it gets there.
        gate.notify_one();
        let seen = run_with(&run, Script::Gated(gate), {
            let run = run.clone();
            move |update| {
                if *update == Update::Event(1) {
                    run.reset();
                }
            }
        });
        assert_eq!(*seen.borrow(), vec![Update::Event(1)]);
        assert!(!run.running());
        // A run after the reset starts clean.
        let seen = run_with(&run, Script::Events(vec![9]), |_| {});
        assert_eq!(*seen.borrow(), vec![Update::Event(9), Update::Finished(Ok(()))]);
    }

    #[test]
    fn a_run_that_panicked_leaves_the_place_to_another() {
        let run = run();
        assert_eq!(*run_with(&run, Script::Panics, |_| {}).borrow(), vec![]);
        assert!(!run.running());
    }

    #[test]
    fn a_question_is_answered() {
        let run = run();
        let seen = run_with(&run, Script::Asks, {
            let run = run.clone();
            move |update| {
                if let Update::Question(_) = update {
                    assert!(run.answer(7));
                }
            }
        });
        assert_eq!(
            *seen.borrow(),
            vec![Update::Question("which?"), Update::Event(7), Update::Finished(Ok(()))]
        );
        assert!(!run.answer(8), "no question waits any more");
    }

    #[test]
    fn a_question_is_dropped_on_cancel() {
        let run = run();
        let seen = run_with(&run, Script::Asks, {
            let run = run.clone();
            move |update| {
                if let Update::Question(_) = update {
                    run.cancel();
                }
            }
        });
        assert_eq!(
            *seen.borrow(),
            vec![Update::Question("which?"), Update::Finished(Err(Failed::Cancelled))]
        );
        assert!(!run.answer(7));
    }

    #[test]
    fn a_load_is_dropped_once_another_starts_or_after_a_reset() {
        let run = run();
        let first = run.load(async { 1 });
        let second = run.load(async { 2 });
        block_on(async {
            assert_eq!(first.await, None);
            assert_eq!(second.await, Some(2));
        });
        let third = run.load(async { 3 });
        run.reset();
        block_on(async { assert_eq!(third.await, None) });
    }
}
