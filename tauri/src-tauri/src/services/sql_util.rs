use rusqlite::Connection;

/// Generate a comma-separated list of `?` placeholders for parameterized IN clauses.
pub fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(",")
}

/// Execute a SELECT COUNT(*) query with bound parameter values (as string slices).
pub fn count_sql<T: AsRef<str>>(
    conn: &Connection,
    sql: &str,
    params: &[T],
) -> Result<i64, String> {
    conn.query_row(
        sql,
        rusqlite::params_from_iter(params.iter().map(|s| s.as_ref())),
        |row| row.get::<_, i64>(0),
    )
    .map_err(|e| e.to_string())
}

/// Execute a DELETE, UPDATE, or INSERT query with bound parameter values (as string slices).
pub fn execute_sql<T: AsRef<str>>(
    conn: &Connection,
    sql: &str,
    params: &[T],
) -> Result<i64, String> {
    conn.execute(
        sql,
        rusqlite::params_from_iter(params.iter().map(|s| s.as_ref())),
    )
    .map(|count| count as i64)
    .map_err(|e| e.to_string())
}
