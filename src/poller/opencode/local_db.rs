//! OpenCode's own record of tokens and cost, read from its local database.
//!
//! OpenCode stores every assistant reply in SQLite with the tokens and cost
//! its model provider reported. Summing them gives usage for people who use
//! OpenCode with their own provider keys, where there is no allowance to
//! poll. The database belongs to OpenCode: it is opened read-only through the
//! SQLite that ships with Windows, and nothing is written to it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use super::non_empty_environment;
use crate::diagnose;
use crate::models::{LocalUsage, TokenTotals};
use crate::winsqlite::{Error, ReadOnlyDatabase, Value};

/// OpenCode's own override for its database file, absolute or relative to
/// its data folder.
const DATABASE_ENV: &str = "OPENCODE_DB";
const FIVE_HOURS_MS: i64 = 5 * 60 * 60 * 1_000;

/// Totals for the last five hours, today and this month, or `None` when no
/// OpenCode database is found or it cannot be read.
pub(super) fn read_local_usage() -> Option<LocalUsage> {
    let path = find_database(&data_directories(), non_empty_environment(DATABASE_ENV))?;
    read_usage(&path, unix_millis(SystemTime::now()))
        .inspect_err(|error| {
            diagnose::log(format!(
                "OpenCode local database {} could not be read: {error}",
                path.display()
            ));
        })
        .ok()
}

/// Where OpenCode keeps its data: `opencode` under `XDG_DATA_HOME` or
/// `~/.local/share`, as the CLI resolves it, then the Windows app data
/// folders some builds use.
fn data_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(data) = non_empty_environment("XDG_DATA_HOME") {
        directories.push(PathBuf::from(data).join("opencode"));
    }
    if let Some(home) = crate::known_folders::home_dir() {
        directories.push(home.join(".local").join("share").join("opencode"));
    }
    if let Some(local) = crate::known_folders::local_app_data_dir() {
        directories.push(local.join("opencode"));
    }
    if let Some(roaming) = crate::known_folders::roaming_app_data_dir() {
        directories.push(roaming.join("opencode"));
    }
    directories.dedup();
    directories
}

/// The database OpenCode is using: the file `OPENCODE_DB` names, otherwise
/// the most recently written `opencode.db` or release-channel
/// `opencode-<channel>.db` in the data folders.
fn find_database(directories: &[PathBuf], configured: Option<String>) -> Option<PathBuf> {
    if let Some(configured) = configured {
        if configured == ":memory:" {
            return None;
        }
        let configured = PathBuf::from(configured);
        if configured.is_absolute() {
            return configured.is_file().then_some(configured);
        }
        return directories
            .iter()
            .map(|directory| directory.join(&configured))
            .find(|path| path.is_file());
    }
    directories
        .iter()
        .filter_map(|directory| std::fs::read_dir(directory).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_database_name(path) && path.is_file())
        .max_by_key(|path| last_write(path))
}

fn is_database_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name == "opencode.db" || (name.starts_with("opencode-") && name.ends_with(".db"))
        })
}

/// OpenCode writes through SQLite's write-ahead log, which changes before the
/// database file itself does.
fn last_write(path: &Path) -> Option<SystemTime> {
    let modified = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
    };
    let mut log = OsString::from(path.as_os_str());
    log.push("-wal");
    modified(path).max(modified(Path::new(&log)))
}

fn unix_millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// Where each window starts, in Unix milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Windows {
    five_hour: i64,
    today: i64,
    month: i64,
}

impl Windows {
    /// The five-hour window reaches into last month on the 1st.
    fn earliest(self) -> i64 {
        self.five_hour.min(self.today).min(self.month)
    }
}

/// The windows ending at `now_ms`. SQLite's `localtime` follows the Windows
/// time zone, so its date functions give local midnight and the first of the
/// month without converting time zones here.
fn local_windows(database: &ReadOnlyDatabase, now_ms: i64) -> Result<Windows, Error> {
    let row = database
        .first_row(
            "SELECT \
             CAST(strftime('%s', ?1 / 1000, 'unixepoch', 'localtime', 'start of day', 'utc') \
                AS INTEGER), \
             CAST(strftime('%s', ?1 / 1000, 'unixepoch', 'localtime', 'start of month', 'utc') \
                AS INTEGER)",
            &[now_ms],
        )?
        .unwrap_or_default();
    let seconds = |index: usize| row.get(index).and_then(Value::as_i64);
    match (seconds(0), seconds(1)) {
        (Some(today), Some(month)) => Ok(Windows {
            five_hour: now_ms.saturating_sub(FIVE_HOURS_MS),
            today: today.saturating_mul(1_000),
            month: month.saturating_mul(1_000),
        }),
        _ => Err(Error::new("SQLite could not work out local midnight")),
    }
}

/// The tables OpenCode has kept assistant replies in, newest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Table {
    /// `session_message`, leaving out the earlier replies a forked session
    /// copied, as OpenCode's own statistics do.
    Messages,
    /// `session_message` in databases from before sessions could be forked.
    MessagesWithoutForks,
    /// `message`, used before `session_message`. OpenCode copies it into
    /// `session_message` when it upgrades the database and keeps the old table.
    Legacy,
}

impl Table {
    /// Rows of `time_created` and then either the six usage figures or, when
    /// SQLite has no JSON functions, the reply's JSON.
    fn sql(self, json_functions: bool) -> String {
        let usage = if json_functions {
            "json_extract(m.data, '$.tokens.input'), json_extract(m.data, '$.tokens.output'), \
             json_extract(m.data, '$.tokens.reasoning'), \
             json_extract(m.data, '$.tokens.cache.read'), \
             json_extract(m.data, '$.tokens.cache.write'), json_extract(m.data, '$.cost')"
        } else {
            "m.data"
        };
        match self {
            Self::Messages => format!(
                "SELECT m.time_created, {usage} FROM session_message AS m \
                 JOIN session_v2 AS s ON s.id = m.session_id \
                 WHERE m.type = 'assistant' AND m.time_created >= ?1 \
                 AND (s.fork_session_id IS NULL OR m.time_created >= s.time_created)"
            ),
            Self::MessagesWithoutForks => format!(
                "SELECT m.time_created, {usage} FROM session_message AS m \
                 WHERE m.type = 'assistant' AND m.time_created >= ?1"
            ),
            Self::Legacy => {
                let assistant = if json_functions {
                    " AND json_extract(m.data, '$.role') = 'assistant'"
                } else {
                    ""
                };
                format!(
                    "SELECT m.time_created, {usage} FROM message AS m \
                     WHERE m.time_created >= ?1{assistant}"
                )
            }
        }
    }
}

fn read_usage(path: &Path, now_ms: i64) -> Result<LocalUsage, Error> {
    let database = ReadOnlyDatabase::open(path)?;
    let windows = local_windows(&database, now_ms)?;
    read_windows(&database, windows)
}

fn read_windows(database: &ReadOnlyDatabase, windows: Windows) -> Result<LocalUsage, Error> {
    let mut last_error = None;
    for table in tables_to_read(database)? {
        for json_functions in [true, false] {
            match sum_rows(database, &table.sql(json_functions), windows) {
                Ok(usage) => return Ok(usage),
                Err(error) => last_error = Some(error),
            }
        }
    }
    Err(last_error.unwrap_or_else(|| Error::new("no OpenCode message table")))
}

fn tables_to_read(database: &ReadOnlyDatabase) -> Result<&'static [Table], Error> {
    let mut messages = false;
    let mut legacy = false;
    database.for_each_row(
        "SELECT name FROM sqlite_master WHERE type = 'table' \
         AND name IN ('session_message', 'message')",
        &[],
        |row| match row.first().and_then(Value::as_text) {
            Some("session_message") => messages = true,
            Some("message") => legacy = true,
            _ => {}
        },
    )?;
    let replies_moved = messages
        && database
            .first_row(
                "SELECT 1 FROM session_message WHERE type = 'assistant' LIMIT 1",
                &[],
            )?
            .is_some();
    Ok(if replies_moved || (messages && !legacy) {
        &[Table::Messages, Table::MessagesWithoutForks]
    } else if legacy {
        &[Table::Legacy]
    } else {
        &[]
    })
}

fn sum_rows(database: &ReadOnlyDatabase, sql: &str, windows: Windows) -> Result<LocalUsage, Error> {
    let mut usage = LocalUsage::default();
    database.for_each_row(sql, &[windows.earliest()], |row| {
        let Some((time, totals)) = row_totals(&row) else {
            return;
        };
        for (start, sum) in [
            (windows.five_hour, &mut usage.five_hour),
            (windows.today, &mut usage.today),
            (windows.month, &mut usage.month),
        ] {
            if time >= start {
                add(sum, &totals);
            }
        }
    })?;
    Ok(usage)
}

/// A reply's JSON, for SQLite builds without JSON functions.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Reply {
    /// Only in the legacy table, where user messages share it.
    role: Option<String>,
    tokens: ReplyTokens,
    cost: Option<f64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ReplyTokens {
    input: Option<f64>,
    output: Option<f64>,
    reasoning: Option<f64>,
    cache: ReplyCache,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ReplyCache {
    read: Option<f64>,
    write: Option<f64>,
}

fn row_totals(row: &[Value]) -> Option<(i64, TokenTotals)> {
    let time = row.first()?.as_i64()?;
    let totals = if let [_, data] = row {
        let reply: Reply = serde_json::from_str(data.as_text()?).ok()?;
        if reply
            .role
            .as_deref()
            .is_some_and(|role| role != "assistant")
        {
            return None;
        }
        TokenTotals {
            input: count(reply.tokens.input),
            output: count(reply.tokens.output),
            reasoning: count(reply.tokens.reasoning),
            cache_read: count(reply.tokens.cache.read),
            cache_write: count(reply.tokens.cache.write),
            cost: dollars(reply.cost),
        }
    } else {
        let column = |index: usize| row.get(index).and_then(Value::as_f64);
        TokenTotals {
            input: count(column(1)),
            output: count(column(2)),
            reasoning: count(column(3)),
            cache_read: count(column(4)),
            cache_write: count(column(5)),
            cost: dollars(column(6)),
        }
    };
    Some((time, totals))
}

/// A token count; anything negative, fractional or not a number counts as none.
fn count(value: Option<f64>) -> u64 {
    value
        .filter(|value| value.is_finite() && *value >= 0.0 && value.fract() == 0.0)
        .map_or(0, |value| value.min(u64::MAX as f64) as u64)
}

fn dollars(value: Option<f64>) -> f64 {
    value
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(0.0)
}

fn add(sum: &mut TokenTotals, reply: &TokenTotals) {
    sum.input = sum.input.saturating_add(reply.input);
    sum.output = sum.output.saturating_add(reply.output);
    sum.reasoning = sum.reasoning.saturating_add(reply.reasoning);
    sum.cache_read = sum.cache_read.saturating_add(reply.cache_read);
    sum.cache_write = sum.cache_write.saturating_add(reply.cache_write);
    sum.cost += reply.cost;
}

#[cfg(test)]
mod tests;
