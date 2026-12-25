use super::*;

use crate::winsqlite::create_test_database;

const WINDOWS: Windows = Windows {
    five_hour: 3_000_000,
    today: 2_000_000,
    month: 1_000_000,
};

const SESSIONS: &str = "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, fork_session_id TEXT, \
                        time_created INTEGER NOT NULL);";
const MESSAGES: &str = "CREATE TABLE session_message (id TEXT PRIMARY KEY, \
                        session_id TEXT NOT NULL, type TEXT NOT NULL, seq INTEGER NOT NULL, \
                        time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, \
                        data TEXT NOT NULL);";
const LEGACY: &str = "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, \
                      time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, \
                      data TEXT NOT NULL);";

fn reply(input: u64, cost: f64) -> String {
    format!(
        r#"{{"type":"assistant","cost":{cost},"tokens":{{"input":{input},"output":2,"reasoning":1,"cache":{{"read":10,"write":3}}}}}}"#
    )
}

fn message(id: &str, session: &str, kind: &str, time: i64, data: &str) -> String {
    format!(
        "INSERT INTO session_message VALUES ('{id}', '{session}', '{kind}', 0, {time}, {time}, \
         '{data}');"
    )
}

fn legacy(id: &str, time: i64, data: &str) -> String {
    format!("INSERT INTO message VALUES ('{id}', 'ses_1', {time}, {time}, '{data}');")
}

fn totals(input: u64, replies: u64, cost: f64) -> TokenTotals {
    TokenTotals {
        input,
        output: 2 * replies,
        reasoning: replies,
        cache_read: 10 * replies,
        cache_write: 3 * replies,
        cost,
    }
}

fn database(sql: &str) -> (tempfile::TempDir, ReadOnlyDatabase) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("opencode.db");
    create_test_database(&path, sql);
    let database = ReadOnlyDatabase::open(&path).unwrap();
    (folder, database)
}

#[test]
fn sums_replies_into_each_window_without_forked_copies() {
    let sql = [
        SESSIONS.to_string(),
        MESSAGES.to_string(),
        "INSERT INTO session_v2 VALUES ('ses_1', NULL, 100), ('ses_2', 'ses_1', 3000000);".into(),
        message("m1", "ses_1", "assistant", 3_500_000, &reply(100, 0.25)),
        message("m2", "ses_1", "assistant", 2_500_000, &reply(10, 0.5)),
        message("m3", "ses_1", "assistant", 1_500_000, &reply(1, 1.0)),
        message("m4", "ses_1", "assistant", 500_000, &reply(7, 8.0)),
        // A user message is never a reply, whatever its JSON holds.
        message("m5", "ses_1", "user", 3_600_000, &reply(999, 9.0)),
        // A fork copies the replies before it; only newer ones are its own.
        message("m6", "ses_2", "assistant", 2_500_000, &reply(10, 0.5)),
        message("m7", "ses_2", "assistant", 3_200_000, &reply(3, 0.0)),
    ]
    .concat();
    let (_folder, database) = database(&sql);

    let expected = LocalUsage {
        five_hour: totals(103, 2, 0.25),
        today: totals(113, 3, 0.75),
        month: totals(114, 4, 1.75),
    };
    assert_eq!(read_windows(&database, WINDOWS).unwrap(), expected);
    // SQLite builds without JSON functions get the same figures.
    assert_eq!(
        sum_rows(&database, &Table::Messages.sql(false), WINDOWS).unwrap(),
        expected
    );
    assert_eq!(expected.month.tokens(), 114 + 4 * (2 + 1 + 10 + 3));
}

#[test]
fn reads_replies_without_fork_columns() {
    let sql = [
        MESSAGES.to_string(),
        message("m1", "ses_1", "assistant", 3_500_000, &reply(100, 0.25)),
    ]
    .concat();
    let (_folder, database) = database(&sql);

    let usage = read_windows(&database, WINDOWS).unwrap();
    assert_eq!(usage.five_hour, totals(100, 1, 0.25));
    assert_eq!(usage.month, totals(100, 1, 0.25));
}

#[test]
fn reads_the_legacy_table_until_replies_move() {
    let assistant = r#"{"role":"assistant","cost":0.5,"tokens":{"input":40,"output":2,"reasoning":1,"cache":{"read":10,"write":3}}}"#;
    let user = r#"{"role":"user","tokens":{"input":999}}"#;
    let sql = [
        MESSAGES.to_string(),
        LEGACY.to_string(),
        legacy("m1", 3_500_000, assistant),
        legacy("m2", 3_600_000, user),
    ]
    .concat();
    let (_folder, database) = database(&sql);

    let expected = totals(40, 1, 0.5);
    let usage = read_windows(&database, WINDOWS).unwrap();
    assert_eq!(usage.five_hour, expected);
    assert_eq!(usage.month, expected);
    assert_eq!(
        sum_rows(&database, &Table::Legacy.sql(false), WINDOWS)
            .unwrap()
            .month,
        expected
    );
}

#[test]
fn counts_migrated_replies_once() {
    let sql = [
        MESSAGES.to_string(),
        LEGACY.to_string(),
        message("m1", "ses_1", "assistant", 3_500_000, &reply(100, 0.25)),
        legacy("m1", 3_500_000, &reply(100, 0.25).replace("type", "role")),
    ]
    .concat();
    let (_folder, database) = database(&sql);

    assert_eq!(
        read_windows(&database, WINDOWS).unwrap().month,
        totals(100, 1, 0.25)
    );
}

#[test]
fn a_new_database_reports_zero_and_others_are_errors() {
    let (_folder, empty) = database(MESSAGES);
    assert_eq!(
        read_windows(&empty, WINDOWS).unwrap(),
        LocalUsage::default()
    );

    let (_folder, unrelated) = database("CREATE TABLE other (id INTEGER);");
    assert!(read_windows(&unrelated, WINDOWS).is_err());
}

#[test]
fn local_windows_end_now() {
    let now = 1_800_000_000_000;
    let windows = local_windows(now).unwrap();
    assert_eq!(windows.five_hour, now - FIVE_HOURS_MS);
    assert!(windows.today <= now && now - windows.today < 26 * 60 * 60 * 1_000);
    assert!(windows.month <= windows.today);
    assert!(windows.today - windows.month < 31 * 24 * 60 * 60 * 1_000);
    // Time zone offsets are whole quarter hours.
    assert_eq!(windows.today % (15 * 60 * 1_000), 0);
    assert_eq!(windows.earliest(), windows.month.min(windows.five_hour));
}

#[test]
fn reads_a_database_file_up_to_now() {
    let now = 1_800_000_000_000;
    let (folder, _database) = database(&format!(
        "{MESSAGES} {}",
        message("m1", "ses_1", "assistant", now - 1_000, &reply(7, 0.5))
    ));
    let path = folder.path().join("opencode.db");
    assert_eq!(read_usage(&path, now).unwrap().five_hour, totals(7, 1, 0.5));
}

#[test]
fn reply_json_gives_the_same_totals() {
    let row = |data: &str| row_totals(&[Value::Integer(5), Value::Text(data.into())]);
    assert_eq!(row(&reply(7, 0.5)), Some((5, totals(7, 1, 0.5))));
    assert_eq!(row(r#"{"role":"user"}"#), None);
    assert_eq!(row("not json"), None);
    // Missing, negative and fractional figures count as nothing.
    assert_eq!(
        row(r#"{"cost":-1,"tokens":{"input":-4,"output":1.5}}"#),
        Some((5, TokenTotals::default()))
    );
}

#[test]
fn finds_the_most_recently_written_database() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let directories = [first.path().to_path_buf(), second.path().to_path_buf()];
    let touch = |path: PathBuf, seconds: u64| {
        std::fs::write(&path, b"").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(seconds))
            .unwrap();
        path
    };

    assert_eq!(find_database(&directories, None), None);
    let stable = touch(first.path().join("opencode.db"), 1_000);
    touch(first.path().join("opencode.db-wal"), 5_000);
    let beta = touch(second.path().join("opencode-beta.db"), 3_000);
    touch(second.path().join("other.db"), 9_000);
    touch(second.path().join("opencode-beta.db.bak"), 9_000);

    // The write-ahead log shows which database OpenCode used last.
    assert_eq!(find_database(&directories, None), Some(stable.clone()));
    touch(second.path().join("opencode-beta.db-wal"), 7_000);
    assert_eq!(find_database(&directories, None), Some(beta.clone()));

    // OPENCODE_DB, absolute or relative to a data folder, wins.
    assert_eq!(
        find_database(&directories, Some(stable.display().to_string())),
        Some(stable)
    );
    assert_eq!(
        find_database(&directories, Some("opencode-beta.db".into())),
        Some(beta)
    );
    assert_eq!(find_database(&directories, Some(":memory:".into())), None);
    assert_eq!(find_database(&directories, Some("missing.db".into())), None);
}
