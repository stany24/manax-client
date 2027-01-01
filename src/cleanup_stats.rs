//! What the cleanup did to the images of the processing folder, shown on the auto upload tab until the upload starts.
//! Kept as long as the upload page.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::PoisonError;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::App;
use crate::cleanup::{self, Step, Weight};
use crate::navigation::Page;
use crate::runtime::compute;
use crate::server_settings::human_size;
use crate::ui_int::to_ui;
use crate::upload::UploadPage;
use crate::{CleanupStats, CleanupWeight, UploadData};

#[derive(Default)]
pub struct Stats {
    extracted: Cell<Option<Weight>>,
    split: Cell<Option<Weight>>,
    merged: Cell<Option<Weight>>,
    /// After the manual cleanup.
    cleaned: Cell<Option<Weight>>,
    /// Images deleted and merges made by hand.
    changes: Cell<(usize, usize)>,
    /// The images saved in the editor, each counted once.
    edited: RefCell<HashSet<PathBuf>>,
    /// Of every run of the auto cleanup.
    duration: Cell<Duration>,
    /// The upload started: it takes the images away.
    closed: Cell<bool>,
}

impl Stats {
    pub fn reset(&self) {
        self.extracted.take();
        self.restarted();
        self.cleaned.take();
        self.changes.take();
        self.edited.take();
        self.duration.take();
    }

    /// The auto cleanup runs, maybe again: only what it started from the first time still holds.
    pub fn restarted(&self) {
        self.split.take();
        self.merged.take();
    }

    pub fn weighed(&self, step: Step, weight: Weight) {
        match step {
            Step::Extracted => self.started_from(weight),
            Step::Split => self.split.set(Some(weight)),
            Step::Merged => self.merged.set(Some(weight)),
        }
    }

    /// The first weight stays: a second run starts from images already converted.
    fn started_from(&self, weight: Weight) {
        self.extracted.set(self.extracted.get().or(Some(weight)));
    }

    pub fn lasted(&self, duration: Duration) {
        self.duration.set(self.duration.get() + duration);
    }

    pub fn edited(&self, image: &Path) {
        self.edited.borrow_mut().insert(image.to_path_buf());
    }

    pub fn close(&self) {
        self.closed.set(true);
    }

    fn weights(&self) -> Vec<(&'static str, Weight)> {
        [
            ("Extracted", &self.extracted),
            ("Split", &self.split),
            ("Merged", &self.merged),
            ("Cleaned", &self.cleaned),
        ]
        .into_iter()
        .filter_map(|(step, weight)| Some((step, weight.get()?)))
        .collect()
    }

    /// In percent of the weight at the start, negative when it grew.
    fn saved(&self) -> Option<i32> {
        let before = self.extracted.get().filter(|weight| weight.bytes > 0)?;
        let after = self.cleaned.get()?;
        Some(((1.0 - after.bytes as f64 / before.bytes as f64) * 100.0).round() as i32)
    }

    fn shown(&self) -> bool {
        !self.closed.get() && self.cleaned.get().is_some_and(|weight| weight.images > 0)
    }

    fn to_ui(&self) -> CleanupStats {
        let weights = self.weights();
        let most_bytes = weights.iter().map(|(_, weight)| weight.bytes).max().unwrap_or_default();
        let most_images = weights
            .iter()
            .map(|(_, weight)| weight.images)
            .max()
            .unwrap_or_default();
        let weights: Vec<CleanupWeight> = weights
            .into_iter()
            .map(|(step, weight)| {
                let (size, unit) = human_size(i64::try_from(weight.bytes).unwrap_or(i64::MAX));
                CleanupWeight {
                    step: step.into(),
                    images: to_ui(weight.images),
                    size,
                    unit,
                    size_fraction: weight.bytes as f32 / most_bytes.max(1) as f32,
                    images_fraction: weight.images as f32 / most_images.max(1) as f32,
                }
            })
            .collect();
        let (deleted, merged) = self.changes.get();
        let duration = self.duration.get();
        CleanupStats {
            shown: self.shown(),
            weights: ModelRc::new(VecModel::from(weights)),
            has_saved: self.saved().is_some(),
            saved: self.saved().unwrap_or_default(),
            deleted: to_ui(deleted),
            merged: to_ui(merged),
            edited: to_ui(self.edited.borrow().len()),
            // Rounded up: 0 is for a cleanup that did not run.
            seconds: to_ui(duration.as_secs() + u64::from(duration.subsec_nanos() > 0)),
        }
    }
}

/// Hands the stats to the window, if their page is the one on screen.
pub fn show(app: &Rc<App>, page: &Rc<UploadPage>) {
    if matches!(app.current_page(), Some(Page::Upload(current)) if Rc::ptr_eq(&current, page)) {
        app.window().global::<UploadData>().set_stats(page.stats.to_ui());
    }
}

/// Weighs the images as they are when the auto cleanup is skipped, unless it ran before.
pub fn weigh_start(app: &Rc<App>, page: &Rc<UploadPage>) {
    if page.stats.extracted.get().is_some() {
        return;
    }
    let processing = app.local.upload.read(|settings| settings.processing_folder.clone());
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        match compute(move || cleanup::weigh(&processing)).await {
            Ok(weight) => page.stats.started_from(weight),
            Err(error) => tracing::warn!(%error, "could not weigh the images before the cleanup"),
        }
        show(&app, &page);
    });
}

/// Weighs the images once the manual cleanup is over, until the upload starts.
pub fn weigh_end(app: &Rc<App>, page: &Rc<UploadPage>) {
    if page.stats.closed.get() {
        return;
    }
    let processing = app.local.upload.read(|settings| settings.processing_folder.clone());
    let edits = page.manual.edits();
    let (app, page) = (app.clone(), page.clone());
    App::spawn(async move {
        let (changes, weight) = compute(move || {
            // Waits for a merge still running, so that it is counted and weighed.
            let changes = edits.lock().unwrap_or_else(PoisonError::into_inner).counts();
            (changes, cleanup::weigh(&processing))
        })
        .await;
        page.stats.changes.set(changes);
        match weight {
            Ok(weight) => page.stats.cleaned.set(Some(weight)),
            Err(error) => tracing::warn!(%error, "could not weigh the images after the cleanup"),
        }
        show(&app, &page);
    });
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use slint::Model;

    use super::Stats;
    use crate::cleanup::{Step, Weight};

    fn weight(images: usize, bytes: u64) -> Weight {
        Weight { images, bytes }
    }

    #[test]
    fn a_second_cleanup_keeps_what_the_first_started_from() {
        let stats = Stats::default();
        stats.weighed(Step::Extracted, weight(10, 1000));
        stats.weighed(Step::Split, weight(14, 600));
        stats.lasted(Duration::from_secs(2));

        stats.restarted();
        stats.weighed(Step::Extracted, weight(14, 600));
        stats.weighed(Step::Split, weight(15, 500));
        stats.weighed(Step::Merged, weight(12, 480));
        stats.lasted(Duration::from_millis(1500));
        stats.cleaned.set(Some(weight(8, 250)));

        assert_eq!(
            stats.weights(),
            [
                ("Extracted", weight(10, 1000)),
                ("Split", weight(15, 500)),
                ("Merged", weight(12, 480)),
                ("Cleaned", weight(8, 250)),
            ]
        );
        assert_eq!(stats.saved(), Some(75));
        assert_eq!(stats.to_ui().seconds, 4);
    }

    #[test]
    fn the_largest_step_fills_its_bar() {
        let stats = Stats::default();
        stats.weighed(Step::Extracted, weight(10, 1000));
        stats.weighed(Step::Split, weight(20, 500));
        stats.cleaned.set(Some(weight(5, 250)));

        let fractions: Vec<_> = stats
            .to_ui()
            .weights
            .iter()
            .map(|step| (step.size_fraction, step.images_fraction))
            .collect();
        assert_eq!(fractions, [(1.0, 0.5), (0.5, 1.0), (0.25, 0.25)]);
    }

    #[test]
    fn a_skipped_cleanup_has_only_a_start_and_an_end() {
        let stats = Stats::default();
        stats.started_from(weight(10, 1000));
        assert!(!stats.shown());
        stats.cleaned.set(Some(weight(9, 1100)));

        assert_eq!(
            stats.weights(),
            [("Extracted", weight(10, 1000)), ("Cleaned", weight(9, 1100))]
        );
        assert_eq!(stats.saved(), Some(-10));
        assert_eq!(stats.to_ui().seconds, 0);
        assert!(stats.shown());
        stats.close();
        assert!(!stats.shown());
    }

    #[test]
    fn an_image_saved_twice_is_edited_once_and_fetching_forgets_all() {
        let stats = Stats::default();
        stats.edited(Path::new("1.webp"));
        stats.edited(Path::new("1.webp"));
        stats.edited(Path::new("2.webp"));
        assert_eq!(stats.to_ui().edited, 2);

        stats.weighed(Step::Extracted, weight(10, 1000));
        stats.reset();
        assert_eq!(stats.to_ui().edited, 0);
        assert!(stats.weights().is_empty());
    }
}
