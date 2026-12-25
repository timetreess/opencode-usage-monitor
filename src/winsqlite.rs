//! Minimal read-only wrapper around SQLite shipped with Windows 10 and 11.
//!
//! Keep this intentionally narrow: the monitor only reads text values and
//! summed figures from application-owned databases. Linking as a raw DLL
//! import avoids bundling SQLite or depending on a Windows SDK import library
//! at build time.
#![allow(unsafe_code, reason = "calls the SQLite library shipped with Windows")]

use std::ffi::{c_char, c_int, c_uchar, CStr, CString};
use std::fmt;
use std::path::Path;
use std::ptr;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READ_ONLY: c_int = 0x0000_0001;
const SQLITE_INTEGER: c_int = 1;
const SQLITE_FLOAT: c_int = 2;
const SQLITE_NULL: c_int = 5;

#[repr(C)]
struct Sqlite3 {
    _private: [u8; 0],
}

#[repr(C)]
struct Sqlite3Stmt {
    _private: [u8; 0],
}

#[link(name = "winsqlite3", kind = "raw-dylib")]
unsafe extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        database: *mut *mut Sqlite3,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(database: *mut Sqlite3) -> c_int;
    fn sqlite3_errmsg(database: *mut Sqlite3) -> *const c_char;
    fn sqlite3_busy_timeout(database: *mut Sqlite3, milliseconds: c_int) -> c_int;
    fn sqlite3_prepare_v2(
        database: *mut Sqlite3,
        sql: *const c_char,
        sql_bytes: c_int,
        statement: *mut *mut Sqlite3Stmt,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_bind_text(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        value: *const c_char,
        value_bytes: c_int,
        destructor: Option<unsafe extern "C" fn(*mut std::ffi::c_void)>,
    ) -> c_int;
    fn sqlite3_bind_int64(statement: *mut Sqlite3Stmt, index: c_int, value: i64) -> c_int;
    fn sqlite3_step(statement: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_column_count(statement: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_column_type(statement: *mut Sqlite3Stmt, column: c_int) -> c_int;
    fn sqlite3_column_int64(statement: *mut Sqlite3Stmt, column: c_int) -> i64;
    fn sqlite3_column_double(statement: *mut Sqlite3Stmt, column: c_int) -> f64;
    fn sqlite3_column_text(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_uchar;
    fn sqlite3_column_bytes(statement: *mut Sqlite3Stmt, column: c_int) -> c_int;
    fn sqlite3_finalize(statement: *mut Sqlite3Stmt) -> c_int;

    #[cfg(test)]
    fn sqlite3_exec(
        database: *mut Sqlite3,
        sql: *const c_char,
        callback: Option<
            unsafe extern "C" fn(
                *mut std::ffi::c_void,
                c_int,
                *mut *mut c_char,
                *mut *mut c_char,
            ) -> c_int,
        >,
        context: *mut std::ffi::c_void,
        error_message: *mut *mut c_char,
    ) -> c_int;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl Error {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

struct Connection {
    raw: *mut Sqlite3,
}

impl Connection {
    fn open_read_only(path: &Path) -> Result<Self, Error> {
        let filename = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| Error("SQLite database path contains a NUL byte".into()))?;
        let mut raw = ptr::null_mut();
        // SAFETY: `filename` is a NUL-terminated CString that outlives the call, `raw` is a live
        // local out pointer, and a null VFS name selects the default VFS.
        let result = unsafe {
            sqlite3_open_v2(
                filename.as_ptr(),
                &mut raw,
                SQLITE_OPEN_READ_ONLY,
                ptr::null(),
            )
        };
        if result == SQLITE_OK && !raw.is_null() {
            let connection = Self { raw };
            // SAFETY: `connection.raw` is the non-null handle sqlite3_open_v2 just returned with SQLITE_OK.
            let result = unsafe { sqlite3_busy_timeout(connection.raw, 1_000) };
            if result != SQLITE_OK {
                return Err(error_message(
                    connection.raw,
                    "unable to set SQLite busy timeout",
                    result,
                ));
            }
            return Ok(connection);
        }

        let error = error_message(raw, "unable to open SQLite database", result);
        if !raw.is_null() {
            // SAFETY: `raw` is the non-null handle from the failed open, which SQLite requires the caller
            // to close; it is closed once here and not used afterwards.
            unsafe {
                let _ = sqlite3_close(raw);
            }
        }
        Err(error)
    }

    fn prepare(&self, sql: &str) -> Result<Statement<'_>, Error> {
        let sql =
            CString::new(sql).map_err(|_| Error("SQLite statement contains a NUL byte".into()))?;
        let mut raw = ptr::null_mut();
        // SAFETY: `self.raw` is an open connection owned by `self`; `sql` is a NUL-terminated CString
        // alive for the call (length -1 = read to NUL); `raw` is a live local out pointer and
        // a null tail pointer is permitted.
        let result =
            unsafe { sqlite3_prepare_v2(self.raw, sql.as_ptr(), -1, &mut raw, ptr::null_mut()) };
        if result != SQLITE_OK || raw.is_null() {
            return Err(error_message(
                self.raw,
                "unable to prepare SQLite statement",
                result,
            ));
        }
        Ok(Statement {
            raw,
            connection: self,
        })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: `self.raw` is the non-null handle this Connection owns; every Statement borrows the
        // Connection, so all statements are finalized before this close runs.
        unsafe {
            let _ = sqlite3_close(self.raw);
        }
    }
}

struct Statement<'connection> {
    raw: *mut Sqlite3Stmt,
    connection: &'connection Connection,
}

impl<'connection> Statement<'connection> {
    /// Binds `value` without copying it, so it must outlive the connection
    /// borrow, and therefore this statement.
    fn bind_text(&mut self, index: c_int, value: &'connection CStr) -> Result<(), Error> {
        let value_bytes = c_int::try_from(value.to_bytes().len())
            .map_err(|_| Error("SQLite parameter is too large".into()))?;
        // SAFETY: `self.raw` is a live prepared statement and `value` points to
        // `value_bytes` bytes. Passing None (SQLITE_STATIC) makes SQLite keep the
        // pointer until the statement is finalized, which `value`'s
        // `'connection` lifetime outlasts.
        let result =
            unsafe { sqlite3_bind_text(self.raw, index, value.as_ptr(), value_bytes, None) };
        if result == SQLITE_OK {
            Ok(())
        } else {
            Err(error_message(
                self.connection.raw,
                "unable to bind SQLite parameter",
                result,
            ))
        }
    }

    fn bind_int64(&mut self, index: c_int, value: i64) -> Result<(), Error> {
        // SAFETY: `self.raw` is a live prepared statement owned by this Statement; SQLite copies
        // the integer, so nothing has to outlive the call.
        let result = unsafe { sqlite3_bind_int64(self.raw, index, value) };
        if result == SQLITE_OK {
            Ok(())
        } else {
            Err(error_message(
                self.connection.raw,
                "unable to bind SQLite parameter",
                result,
            ))
        }
    }

    /// Steps to the next row: `Ok(true)` when one is ready to read.
    fn step(&mut self) -> Result<bool, Error> {
        // SAFETY: `self.raw` is a non-null prepared statement owned by this Statement and not yet
        // finalized.
        match unsafe { sqlite3_step(self.raw) } {
            SQLITE_DONE => Ok(false),
            SQLITE_ROW => Ok(true),
            result => Err(error_message(
                self.connection.raw,
                "unable to read SQLite row",
                result,
            )),
        }
    }

    fn optional_text(&mut self, column: c_int) -> Result<Option<String>, Error> {
        if self.step()? {
            self.column_text(column)
        } else {
            Ok(None)
        }
    }

    /// Column `column` of the row the last `step` stopped on, as text.
    fn column_text(&self, column: c_int) -> Result<Option<String>, Error> {
        // SAFETY: `step` just returned a row on this live statement, so column access is valid;
        // the pointer stays valid until the next step, reset or finalize.
        let text = unsafe { sqlite3_column_text(self.raw, column) };
        if text.is_null() {
            return Ok(None);
        }
        // SAFETY: Same live statement and current row; called after sqlite3_column_text, as SQLite
        // documents, so the length refers to the UTF-8 text already returned.
        let bytes = unsafe { sqlite3_column_bytes(self.raw, column) };
        let bytes = usize::try_from(bytes)
            .map_err(|_| Error("SQLite returned an invalid text length".into()))?;
        // SAFETY: `text` is non-null and points to `bytes` bytes owned by SQLite, valid until the
        // next step/finalize; the slice is copied into a String before either can happen.
        let value = unsafe { std::slice::from_raw_parts(text, bytes) };
        String::from_utf8(value.to_vec())
            .map(Some)
            .map_err(|_| Error("SQLite returned text that is not UTF-8".into()))
    }

    /// Every column of the row the last `step` stopped on, converted to `Value`.
    fn row(&self) -> Result<Vec<Value>, Error> {
        // SAFETY: `self.raw` is a live prepared statement; the column count needs no current row.
        let count = unsafe { sqlite3_column_count(self.raw) };
        (0..count)
            .map(|column| {
                // SAFETY: `step` just returned a row on this live statement and `column` is below
                // the statement's column count.
                let kind = unsafe { sqlite3_column_type(self.raw, column) };
                Ok(match kind {
                    SQLITE_NULL => Value::Null,
                    SQLITE_INTEGER => {
                        // SAFETY: Same live statement, current row and in-range column.
                        Value::Integer(unsafe { sqlite3_column_int64(self.raw, column) })
                    }
                    SQLITE_FLOAT => {
                        // SAFETY: Same live statement, current row and in-range column.
                        Value::Real(unsafe { sqlite3_column_double(self.raw, column) })
                    }
                    _ => self.column_text(column)?.map_or(Value::Null, Value::Text),
                })
            })
            .collect()
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.raw` is the non-null statement prepare() returned; it is finalized exactly
        // once here, while the borrowed Connection is still open.
        unsafe {
            let _ = sqlite3_finalize(self.raw);
        }
    }
}

fn error_message(database: *mut Sqlite3, context: &str, result: c_int) -> Error {
    let detail = if database.is_null() {
        None
    } else {
        // SAFETY: `database` is non-null and is an open (or failed-open, not yet closed) handle at
        // every call site.
        let message = unsafe { sqlite3_errmsg(database) };
        // SAFETY: `message` is non-null and SQLite returns a NUL-terminated string that stays valid
        // until the next call on this handle; it is copied before error_message returns.
        (!message.is_null()).then(|| unsafe { CStr::from_ptr(message) }.to_string_lossy())
    };
    match detail {
        Some(detail) => Error(format!("{context} ({result}): {detail}")),
        None => Error(format!("{context} ({result})")),
    }
}

/// Query column zero from the first row of a read-only, one-parameter query.
pub(crate) fn query_optional_text(
    path: &Path,
    sql: &str,
    parameter: &str,
) -> Result<Option<String>, Error> {
    let parameter = CString::new(parameter)
        .map_err(|_| Error("SQLite parameter contains a NUL byte".into()))?;
    let connection = Connection::open_read_only(path)?;
    let mut statement = connection.prepare(sql)?;
    statement.bind_text(1, &parameter)?;
    statement.optional_text(0)
}

/// A column value as SQLite stored it. Blobs are not read and come back as
/// `Text` only when they hold UTF-8 text.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
}

impl Value {
    pub(crate) fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            // Whole numbers only; a fraction is not a count.
            Self::Real(value) if value.fract() == 0.0 && value.abs() < 9.0e15 => {
                Some(*value as i64)
            }
            _ => None,
        }
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Integer(value) => Some(*value as f64),
            Self::Real(value) => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            _ => None,
        }
    }
}

/// A read-only connection for running several queries against one database.
pub(crate) struct ReadOnlyDatabase {
    connection: Connection,
}

impl ReadOnlyDatabase {
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
        Connection::open_read_only(path).map(|connection| Self { connection })
    }

    /// Runs `sql` with integer parameters `?1`, `?2`, ... and passes each
    /// result row to `on_row`, in order.
    pub(crate) fn for_each_row(
        &self,
        sql: &str,
        parameters: &[i64],
        mut on_row: impl FnMut(Vec<Value>),
    ) -> Result<(), Error> {
        let mut statement = self.connection.prepare(sql)?;
        for (index, parameter) in parameters.iter().enumerate() {
            let index = c_int::try_from(index + 1)
                .map_err(|_| Error("too many SQLite parameters".into()))?;
            statement.bind_int64(index, *parameter)?;
        }
        while statement.step()? {
            on_row(statement.row()?);
        }
        Ok(())
    }

    /// The first row `sql` returns, if any.
    pub(crate) fn first_row(
        &self,
        sql: &str,
        parameters: &[i64],
    ) -> Result<Option<Vec<Value>>, Error> {
        let mut first = None;
        self.for_each_row(sql, parameters, |row| {
            if first.is_none() {
                first = Some(row);
            }
        })?;
        Ok(first)
    }
}

/// Creates a database at `path` and runs `sql` in it, for tests of code that
/// reads databases other applications own.
#[cfg(test)]
pub(crate) fn create_test_database(path: &Path, sql: &str) {
    const SQLITE_OPEN_READ_WRITE: c_int = 0x0000_0002;
    const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
    let filename = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let mut database = ptr::null_mut();
    // SAFETY: `filename` is a NUL-terminated CString that outlives the call, `database` is a
    // live local out pointer, and a null VFS name selects the default VFS.
    let result = unsafe {
        sqlite3_open_v2(
            filename.as_ptr(),
            &mut database,
            SQLITE_OPEN_READ_WRITE | SQLITE_OPEN_CREATE,
            ptr::null(),
        )
    };
    assert_eq!(result, SQLITE_OK);
    let sql = CString::new(sql).unwrap();
    // SAFETY: `database` was opened with SQLITE_OK (asserted above); `sql` is a NUL-terminated
    // CString alive for the call; no callback, context or error-message out pointer is used.
    let result = unsafe {
        sqlite3_exec(
            database,
            sql.as_ptr(),
            None,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    let error = (result != SQLITE_OK).then(|| error_message(database, "exec", result));
    // SAFETY: `database` is the open handle from above with no outstanding statements (exec
    // finalizes its own); it is closed exactly once.
    assert_eq!(unsafe { sqlite3_close(database) }, SQLITE_OK);
    assert_eq!(error, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_optional_text_value_through_windows_sqlite() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("state.vscdb");
        create_test_database(
            &path,
            "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT);\
             INSERT INTO ItemTable VALUES ('cursorAuth/accessToken', 'test-token');",
        );

        let query = "SELECT value FROM ItemTable WHERE key = ?1";
        assert_eq!(
            query_optional_text(&path, query, "cursorAuth/accessToken").unwrap(),
            Some("test-token".into())
        );
        assert_eq!(query_optional_text(&path, query, "missing").unwrap(), None);
    }

    #[test]
    fn reads_typed_rows_with_integer_parameters() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("rows.db");
        create_test_database(
            &path,
            "CREATE TABLE item (id INTEGER, amount REAL, name TEXT);\
             INSERT INTO item VALUES (1, 0.5, 'one'), (2, NULL, 'two'), (3, 2.0, NULL);",
        );

        let database = ReadOnlyDatabase::open(&path).unwrap();
        let mut rows = Vec::new();
        database
            .for_each_row(
                "SELECT id, amount, name FROM item WHERE id >= ?1 ORDER BY id",
                &[2],
                |row| rows.push(row),
            )
            .unwrap();
        assert_eq!(
            rows,
            [
                vec![Value::Integer(2), Value::Null, Value::Text("two".into())],
                vec![Value::Integer(3), Value::Real(2.0), Value::Null],
            ]
        );
        assert_eq!(rows[1][1].as_i64(), Some(2));
        assert_eq!(rows[0][0].as_f64(), Some(2.0));
        assert_eq!(rows[0][2].as_text(), Some("two"));

        assert_eq!(
            database
                .first_row("SELECT COUNT(*) FROM item WHERE id > ?1", &[5])
                .unwrap(),
            Some(vec![Value::Integer(0)])
        );
        assert!(database.first_row("SELECT * FROM missing", &[]).is_err());
    }
}
