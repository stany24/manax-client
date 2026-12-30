//! What an event of the server comes to: the changes the pages follow, and what is left for the store to do.

use manax_library::dto::permission::Permission;
use manax_library::dto::save_point::SavePointDeletionDto;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    Libraries,
    Tags,
    Persons,
    PersonRoles,
    Users,
    Ranks,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The channel came back: everything was forgotten, load again what is shown.
    Resync,
    /// The series are in [`Store::series`](super::Store::series).
    SeriesLoaded,
    /// The key of the error.
    SeriesFailed(String),
    /// Created or updated.
    Serie(i64),
    SerieRemoved(i64),
    Poster(i64),
    Banner(i64),
    PersonPoster(i64),
    /// The volumes of this serie are loaded or changed.
    Volumes(i64),
    /// The serie and the key of the error.
    VolumesFailed(i64, String),
    /// The features are loaded or changed.
    Features,
    /// The key of the error.
    FeaturesFailed(String),
    /// The chapters of this serie are loaded or changed.
    Chapters(i64),
    /// The serie and the key of the error.
    ChaptersFailed(i64, String),
    /// The reads of this serie are loaded.
    ReadsLoaded(i64),
    /// The serie and the key of the error. A page must not ask for the reads again on it: it would never stop.
    ReadsFailed(i64, String),
    /// The read of this chapter is created or deleted.
    Read(i64),
    /// The reads of many chapters are created or deleted at once.
    Reads,
    /// A chapter of a serie whose chapters are not loaded is gone.
    UnknownChapterRemoved,
    /// The catalog is loaded or changed.
    Catalog(Domain),
    /// The catalog and the key of the error.
    CatalogFailed(Domain, String),
    /// The age ratings are loaded or changed.
    AgeRatings,
    /// The key of the error.
    AgeRatingsFailed(String),
    /// A save point was deleted.
    SavePoints,
    /// What the user may do changed.
    Permissions,
    /// The issues, their problems or the chapters they are about are loaded or changed.
    Issues,
    /// The key of the error.
    IssuesFailed(String),
    /// How far the user is in each serie is loaded or changed.
    Progress,
    /// This client reported a read: the history, which the server pushes no event for, changed.
    History,
    /// The key of the error.
    ProgressFailed(String),
    /// The ranks the user gave the series are loaded or changed.
    MyRanks,
    /// The key of the error.
    MyRanksFailed(String),
    /// The user picked another maximum age rating for the home page.
    HomeLimit,
}

/// What an event asks of the client beyond the caches; `Store::apply` runs them.
#[derive(Debug, PartialEq)]
pub enum Effect {
    /// The server counts the chapters finished: asked again when reads or chapters change.
    ReloadProgress,
    /// The reads of this serie changed: asked again.
    ReloadReads(i64),
    /// A deleted rank may have moved the series given it to another: the server says which.
    ReloadMyRanks,
    ReloadAgeRatings,
    /// The server does not say which issues: the list replaces what was known.
    ReloadIssues(IssueKind),
    FetchIssueChapters,
    Notice(Notice),
    Uploads(Uploads),
    Permissions(Vec<Permission>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    Chapter,
    Serie,
}

/// Told to the user whatever page is shown.
#[derive(Debug, PartialEq)]
pub enum Notice {
    /// What was not heard while the channel was down.
    CatchUp,
    DeletionProgressed(SavePointDeletionDto),
    DeletionEnded {
        deletion: SavePointDeletionDto,
        failed: bool,
    },
}

/// What the upload trash follows.
#[derive(Debug, PartialEq, Eq)]
pub enum Uploads {
    /// What was uploaded while the channel was down is looked up.
    ForgetUploaded,
    /// The chapter is on the server.
    Added { serie_id: i64, number: u32 },
}
