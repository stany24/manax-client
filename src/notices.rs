//! The notices over the window: outcomes that close by themselves, and the progress of each save point deletion,
//! which stays and follows the push channel until the deletion ends. A problem of the backup stays until it ends.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use manax_library::dto::save_point::SavePointDeletionDto;
use slint::{ComponentHandle, ModelRc, Timer, VecModel};

use crate::app::{App, bind};
use crate::models::patch;
use crate::runtime::background;
use crate::{AppWindow, Notice, NoticesData};

/// How long a notice stays when it closes by itself.
const SHOWN_FOR: Duration = Duration::from_secs(8);

/// The notices and what is known of the deletions, without the window.
#[derive(Default)]
pub struct Notices {
    list: Vec<Notice>,
    last_id: i32,
    /// The notice following the deletion of each save point.
    progress: HashMap<i64, i32>,
    /// The deletions whose progress was clicked away: it is not shown again.
    dismissed: HashSet<i64>,
    /// When each save point last had news, counted in news received: a catch-up older than it must not undo them.
    news: HashMap<i64, u64>,
    news_count: u64,
    /// The problems lasting now, by key: their notice, `None` once clicked away. Forgotten once the problem ends.
    standing: HashMap<&'static str, Option<i32>>,
    model: Rc<VecModel<Notice>>,
}

fn deletion_notice(key: &str, deletion: &SavePointDeletionDto) -> Notice {
    Notice {
        id: 0,
        key: key.into(),
        path: deletion.path.as_str().into(),
        moved: deletion.moved_series,
        total: deletion.total_series,
    }
}

impl Notices {
    /// Returns the id of the new notice.
    fn push(&mut self, mut notice: Notice) -> i32 {
        self.last_id += 1;
        notice.id = self.last_id;
        self.list.push(notice);
        self.last_id
    }

    fn remove(&mut self, id: i32) {
        self.list.retain(|notice| notice.id != id);
    }

    fn dismiss(&mut self, id: i32) {
        let followed = self.progress.iter().find(|(_, notice)| **notice == id).map(|(&s, _)| s);
        if let Some(save_point) = followed {
            self.progress.remove(&save_point);
            self.dismissed.insert(save_point);
        }
        for notice in self.standing.values_mut() {
            notice.take_if(|shown| *shown == id);
        }
        self.remove(id);
    }

    fn mark_news(&mut self, save_point: i64) {
        self.news_count += 1;
        self.news.insert(save_point, self.news_count);
    }

    fn show_progress(&mut self, deletion: &SavePointDeletionDto) {
        let mut notice = deletion_notice("SavePointDeletionProgress", deletion);
        if let Some(&id) = self.progress.get(&deletion.save_point_id) {
            if let Some(shown) = self.list.iter_mut().find(|shown| shown.id == id) {
                notice.id = id;
                *shown = notice;
            }
        } else if !self.dismissed.contains(&deletion.save_point_id) {
            let id = self.push(notice);
            self.progress.insert(deletion.save_point_id, id);
        }
    }

    fn progressed(&mut self, deletion: &SavePointDeletionDto) {
        self.mark_news(deletion.save_point_id);
        self.show_progress(deletion);
    }

    /// Replaces the progress by the outcome; returns its id.
    fn ended(&mut self, deletion: &SavePointDeletionDto, key: &str) -> i32 {
        self.mark_news(deletion.save_point_id);
        self.dismissed.remove(&deletion.save_point_id);
        if let Some(id) = self.progress.remove(&deletion.save_point_id) {
            self.remove(id);
        }
        self.push(deletion_notice(key, deletion))
    }

    /// Applies the deletions running when `asked` news had been received: the outcome of one that ended while the
    /// channel was down is missed, and its progress would stay forever.
    fn caught_up(&mut self, asked: u64, running: &[SavePointDeletionDto]) {
        let news = self.news.clone();
        let outdated = |save_point: i64| news.get(&save_point).is_none_or(|&at| at <= asked);
        let runs = |save_point: i64| running.iter().any(|d| d.save_point_id == save_point);
        self.dismissed.retain(|&s| runs(s) || !outdated(s));
        let gone: Vec<i64> = self
            .progress
            .keys()
            .copied()
            .filter(|&s| !runs(s) && outdated(s))
            .collect();
        for save_point in gone {
            if let Some(id) = self.progress.remove(&save_point) {
                self.remove(id);
            }
        }
        for deletion in running.iter().filter(|d| outdated(d.save_point_id)) {
            self.show_progress(deletion);
        }
    }

    fn stand(&mut self, key: &'static str, holds: bool) {
        if !holds {
            if let Some(Some(id)) = self.standing.remove(key) {
                self.remove(id);
            }
        } else if !self.standing.contains_key(key) {
            let id = self.push(Notice {
                key: key.into(),
                ..Notice::default()
            });
            self.standing.insert(key, Some(id));
        }
    }

    fn publish(&self) {
        patch(&self.model, self.list.clone(), |notice| notice.id);
    }
}

pub fn attach(app: &Rc<App>, window: &AppWindow) {
    let data = window.global::<NoticesData>();
    data.set_notices(ModelRc::from(app.notices.borrow().model.clone()));
    data.on_dismiss(bind!(app, |app, id| {
        change(&app, |notices| notices.dismiss(id));
    }));
}

fn change<T>(app: &App, work: impl FnOnce(&mut Notices) -> T) -> T {
    let mut notices = app.notices.borrow_mut();
    let result = work(&mut notices);
    notices.publish();
    result
}

fn close_later(app: &Rc<App>, id: i32) {
    let app = Rc::downgrade(app);
    Timer::single_shot(SHOWN_FOR, move || {
        if let Some(app) = app.upgrade() {
            change(&app, |notices| notices.remove(id));
        }
    });
}

/// Shows a notice that closes by itself; `key` is one of `ui/notices.slint` or of `Texts`.
pub fn show(app: &Rc<App>, key: &str) {
    let notice = Notice {
        key: key.into(),
        ..Notice::default()
    };
    let id = change(app, |notices| notices.push(notice));
    close_later(app, id);
}

pub fn deletion_progressed(app: &Rc<App>, deletion: &SavePointDeletionDto) {
    change(app, |notices| notices.progressed(deletion));
}

pub fn deletion_ended(app: &Rc<App>, deletion: &SavePointDeletionDto, failed: bool) {
    let key = if failed {
        "SavePointDeletionFailed"
    } else {
        "SavePointDeletionDone"
    };
    let id = change(app, |notices| notices.ended(deletion, key));
    close_later(app, id);
}

/// Shows the notice `key` while `holds`: once, until the problem ends and comes back.
pub fn stand(app: &App, key: &'static str, holds: bool) {
    change(app, |notices| notices.stand(key, holds));
}

/// Asks for the deletions running, on each connection of the push channel.
pub fn catch_up(app: &Rc<App>) {
    let Some(api) = app.api() else { return };
    let session = api.clone();
    let asked = app.notices.borrow().news_count;
    let app = app.clone();
    App::spawn(async move {
        // Refused without the permission to read the save points, whose deletions are not notified either.
        let Ok(running) = background(async move { api.save_point_deletions().await }).await else {
            return;
        };
        if app.api().is_some_and(|current| Arc::ptr_eq(&current, &session)) {
            change(&app, |notices| notices.caught_up(asked, &running));
        }
    });
}

/// Forgets everything, when the session ends.
pub fn clear(app: &App) {
    change(app, |notices| {
        *notices = Notices {
            // Their timers may still run.
            last_id: notices.last_id,
            model: notices.model.clone(),
            ..Notices::default()
        };
    });
}

#[cfg(test)]
mod tests {
    use manax_library::dto::save_point::SavePointDeletionDto;

    use super::Notices;

    fn deletion(moved: i32) -> SavePointDeletionDto {
        SavePointDeletionDto {
            save_point_id: 1,
            path: "/data".into(),
            moved_series: moved,
            total_series: 5,
        }
    }

    fn shown(notices: &Notices) -> Vec<(&str, i32)> {
        notices.list.iter().map(|n| (n.key.as_str(), n.moved)).collect()
    }

    #[test]
    fn a_standing_notice_is_shown_once_per_problem() {
        let mut notices = Notices::default();
        notices.stand("BackupUnreachable", true);
        notices.stand("BackupUnreachable", true);
        assert_eq!(shown(&notices), [("BackupUnreachable", 0)]);
        notices.dismiss(notices.list[0].id);
        notices.stand("BackupUnreachable", true);
        assert_eq!(shown(&notices), []);
        notices.stand("BackupUnreachable", false);
        notices.stand("BackupUnreachable", true);
        assert_eq!(shown(&notices), [("BackupUnreachable", 0)]);
        notices.stand("BackupUnreachable", false);
        assert_eq!(shown(&notices), []);
    }

    #[test]
    fn the_progress_is_one_notice_until_the_outcome_replaces_it() {
        let mut notices = Notices::default();
        notices.progressed(&deletion(1));
        notices.progressed(&deletion(2));
        assert_eq!(shown(&notices), [("SavePointDeletionProgress", 2)]);
        notices.ended(&deletion(5), "SavePointDeletionDone");
        assert_eq!(shown(&notices), [("SavePointDeletionDone", 5)]);
    }

    #[test]
    fn a_dismissed_progress_stays_away_but_not_the_outcome() {
        let mut notices = Notices::default();
        notices.progressed(&deletion(1));
        notices.dismiss(notices.list[0].id);
        notices.progressed(&deletion(2));
        notices.caught_up(notices.news_count, &[deletion(3)]);
        assert_eq!(shown(&notices), []);
        notices.ended(&deletion(3), "SavePointDeletionFailed");
        assert_eq!(shown(&notices), [("SavePointDeletionFailed", 3)]);
    }

    #[test]
    fn catching_up_follows_the_server() {
        let mut notices = Notices::default();
        notices.caught_up(0, &[deletion(2)]);
        assert_eq!(shown(&notices), [("SavePointDeletionProgress", 2)]);
        // Ended while the channel was down.
        notices.caught_up(notices.news_count, &[]);
        assert_eq!(shown(&notices), []);
    }

    #[test]
    fn news_received_since_it_was_asked_win_over_a_catch_up() {
        let mut notices = Notices::default();
        let asked = notices.news_count;
        notices.progressed(&deletion(4));
        notices.caught_up(asked, &[]);
        assert_eq!(shown(&notices), [("SavePointDeletionProgress", 4)]);
        notices.ended(&deletion(5), "SavePointDeletionDone");
        notices.caught_up(asked, &[deletion(4)]);
        assert_eq!(shown(&notices), [("SavePointDeletionDone", 5)]);
    }
}
