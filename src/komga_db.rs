//! The reading progress of every Komga user, read from a copy of Komga's `database.sqlite` on this computer: its API
//! only tells the progress of the account signed in. Nothing is written to the database.

use std::collections::HashMap;
use std::path::Path;

use manax_library::chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row};

use crate::komga::ReadProgress;

/// By user id, then by book id.
pub type Progress = HashMap<String, HashMap<String, ReadProgress>>;

#[derive(Debug)]
pub enum Error {
    /// Not a database, or not one of Komga.
    Unreadable(rusqlite::Error),
    /// It holds none of the users: the database of another server.
    OtherServer,
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Error::Unreadable(error)
    }
}

/// The progress of these users. A user the database does not know has none.
pub fn read(path: &Path, users: &[String]) -> Result<Progress, Error> {
    let database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut known = database.prepare("SELECT COUNT(*) FROM USER WHERE ID = ?1")?;
    let mut reads = database.prepare(
        "SELECT BOOK_ID, PAGE, COMPLETED, COALESCE(READ_DATE, LAST_MODIFIED_DATE) FROM READ_PROGRESS WHERE USER_ID = ?1",
    )?;
    let mut progress = Progress::new();
    let mut found = false;
    for user in users {
        found |= known.query_row([user], |row| row.get::<_, i64>(0))? > 0;
        let books = reads.query_map([user], |row| {
            let read = ReadProgress {
                page: row.get(1)?,
                completed: row.get(2)?,
                read_date: date(row, 3)?,
            };
            Ok((row.get(0)?, read))
        })?;
        progress.insert(user.clone(), books.collect::<Result<_, _>>()?);
    }
    if found || users.is_empty() {
        Ok(progress)
    } else {
        Err(Error::OtherServer)
    }
}

/// Komga stores its dates in UTC, as text or as milliseconds.
fn date(row: &Row, column: usize) -> rusqlite::Result<DateTime<Utc>> {
    let date = match row.get_ref(column)? {
        ValueRef::Integer(milliseconds) => DateTime::from_timestamp_millis(milliseconds),
        ValueRef::Text(text) => std::str::from_utf8(text).ok().and_then(|text| {
            let text = text.replace('T', " ");
            let text = text.trim_end_matches('Z');
            NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f")
                .ok()
                .map(|date| date.and_utc())
        }),
        _ => None,
    };
    date.ok_or_else(|| {
        let kind = row
            .get_ref(column)
            .map_or(rusqlite::types::Type::Null, |value| value.data_type());
        rusqlite::Error::InvalidColumnType(column, "date".into(), kind)
    })
}

/// A database with the tables of Komga the migration reads, for the tests.
#[cfg(test)]
pub fn stand_in(path: &Path, users: &[&str], reads: &[(&str, &str, i64, bool)]) {
    let database = Connection::open(path).unwrap();
    database
        .execute_batch(
            "CREATE TABLE USER (ID varchar PRIMARY KEY);
             CREATE TABLE READ_PROGRESS (BOOK_ID varchar, USER_ID varchar, PAGE int, COMPLETED boolean,
                                         READ_DATE datetime, LAST_MODIFIED_DATE datetime);",
        )
        .unwrap();
    for user in users {
        database.execute("INSERT INTO USER VALUES (?1)", [user]).unwrap();
    }
    for (book, user, page, completed) in reads {
        database
            .execute(
                "INSERT INTO READ_PROGRESS VALUES (?1, ?2, ?3, ?4, NULL, '2024-02-03 04:05:06.5')",
                rusqlite::params![book, user, page, completed],
            )
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_progress_of_the_users_asked_for_is_read() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("database.sqlite");
        stand_in(&path, &["u1", "u2"], &[("b1", "u1", 3, false), ("b1", "u2", 9, true)]);
        let progress = read(&path, &["u1".to_owned()]).unwrap();
        assert_eq!(progress.len(), 1);
        let read_of_one = &progress["u1"]["b1"];
        assert_eq!((read_of_one.page, read_of_one.completed), (3, false));
        assert_eq!(read_of_one.read_date.to_rfc3339(), "2024-02-03T04:05:06.500+00:00");
        assert!(matches!(read(&path, &["other".to_owned()]), Err(Error::OtherServer)));
        assert!(matches!(
            read(&folder.path().join("missing"), &[]),
            Err(Error::Unreadable(_))
        ));
    }
}
