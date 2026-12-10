use std::{borrow::Cow, fmt, sync::LazyLock};

use futures_util::TryStreamExt;
use regex::Regex;
use sqlx::Either;
use sqlx::{Any, AnyPool, Executor};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseKind {
    Sqlite,
    Postgres,
    #[serde(rename = "mysql", alias = "my_sql")]
    MySql,
}

impl DatabaseKind {
    pub fn from_url(url: &str) -> Result<Self, String> {
        let (scheme, _) = url
            .split_once("://")
            .ok_or_else(|| "database URL must include a supported scheme".to_string())?;
        match scheme.to_ascii_lowercase().as_str() {
            "sqlite" => Ok(Self::Sqlite),
            "postgres" | "postgresql" => Ok(Self::Postgres),
            "mysql" => Ok(Self::MySql),
            _ => Err(format!("unsupported database URL scheme: {scheme}")),
        }
    }
}

static SQLX_DRIVERS: LazyLock<()> = LazyLock::new(sqlx::any::install_default_drivers);

pub fn install_drivers() {
    LazyLock::force(&SQLX_DRIVERS);
}

#[derive(Clone)]
pub struct DatabasePool {
    pool: AnyPool,
    kind: DatabaseKind,
    maintenance: crate::maintenance::Maintenance,
}

impl fmt::Debug for DatabasePool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DatabasePool")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl DatabasePool {
    pub fn new(pool: AnyPool, kind: DatabaseKind) -> Self {
        Self {
            pool,
            kind,
            maintenance: Default::default(),
        }
    }

    pub fn kind(&self) -> DatabaseKind {
        self.kind
    }
    pub fn maintenance(&self) -> &crate::maintenance::Maintenance {
        &self.maintenance
    }

    pub fn raw(&self) -> &AnyPool {
        &self.pool
    }

    /// Holds a dedicated session for the lifetime of the gateway. Losing it
    /// terminates serving so orphan recovery cannot race another instance.
    pub async fn acquire_instance_lock(&self) -> Result<Option<InstanceLock>, String> {
        if self.kind == DatabaseKind::Sqlite {
            return Ok(None);
        }
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        connection.close_on_drop();
        let acquired = match self.kind {
            DatabaseKind::Postgres => {
                sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(7365704261)")
                    .fetch_one(&mut *connection)
                    .await
                    .map_err(|error| error.to_string())?
            }
            DatabaseKind::MySql => {
                sqlx::query_scalar::<_, i64>(
                    "SELECT GET_LOCK(CONCAT('sepia:', SHA2(DATABASE(), 224)), 0)",
                )
                .fetch_one(&mut *connection)
                .await
                .map_err(|error| error.to_string())?
                    == 1
            }
            DatabaseKind::Sqlite => unreachable!(),
        };
        if !acquired {
            return Err("another gateway is already using this database".into());
        }
        Ok(Some(InstanceLock(tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if sqlx::query("SELECT 1")
                    .execute(&mut *connection)
                    .await
                    .is_err()
                {
                    eprintln!("database instance lock connection lost; stopping gateway");
                    std::process::exit(1);
                }
            }
        }))))
    }

    pub async fn begin(&self) -> Result<DatabaseTransaction<'_>, sqlx::Error> {
        let mut transaction = self.pool.begin().await?;
        if self.kind != DatabaseKind::Sqlite {
            sqlx::query("SELECT id FROM sepia_write_lock WHERE id = 1 FOR UPDATE")
                .fetch_one(&mut *transaction)
                .await?;
        }
        Ok(DatabaseTransaction {
            transaction,
            kind: self.kind,
        })
    }

    pub async fn begin_with(
        &self,
        statement: &'static str,
    ) -> Result<DatabaseTransaction<'_>, sqlx::Error> {
        if self.kind != DatabaseKind::Sqlite {
            return self.begin().await;
        }
        Ok(DatabaseTransaction {
            transaction: self.pool.begin_with(statement).await?,
            kind: self.kind,
        })
    }
}

pub struct InstanceLock(tokio::task::JoinHandle<()>);

impl Drop for InstanceLock {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct DatabaseTransaction<'c> {
    transaction: sqlx::Transaction<'c, Any>,
    kind: DatabaseKind,
}

impl fmt::Debug for DatabaseTransaction<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DatabaseTransaction")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl DatabaseTransaction<'_> {
    pub async fn commit(self) -> Result<(), sqlx::Error> {
        self.transaction.commit().await
    }

    pub async fn rollback(self) -> Result<(), sqlx::Error> {
        self.transaction.rollback().await
    }
}
pub async fn insert_id<'e, 'q, E, X>(
    executor: X,
    kind: DatabaseKind,
    mut query: E,
) -> Result<i64, sqlx::Error>
where
    'q: 'e,
    E: 'q + sqlx::Execute<'q, Any>,
    X: Executor<'e, Database = Any>,
{
    if kind == DatabaseKind::MySql {
        return executor
            .execute(query)
            .await?
            .last_insert_id()
            .ok_or_else(|| sqlx::Error::Configuration("insert did not return an id".into()));
    }
    let sql = format!("{} RETURNING id", query.sql().trim_end_matches(';'));
    let arguments = query
        .take_arguments()
        .map_err(sqlx::Error::Encode)?
        .unwrap_or_default();
    let row = executor
        .fetch_one(sqlx::query_with(&sql, arguments).persistent(query.persistent()))
        .await?;
    sqlx::Row::try_get(&row, 0)
}

fn translated_sql(sql: &str, kind: DatabaseKind) -> Cow<'_, str> {
    match kind {
        DatabaseKind::Sqlite => Cow::Borrowed(sql),
        DatabaseKind::Postgres => {
            Cow::Owned(rewrite_postgres_placeholders(&rewrite_postgres_sql(sql)))
        }
        DatabaseKind::MySql => Cow::Owned(rewrite_mysql_sql(sql)),
    }
}

fn rewrite_postgres_sql(sql: &str) -> String {
    static FLAGS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(enabled|disabled|is_default|list_members|mcp_enabled|mcp_write|background|cancel_requested|model_bound)\s*=\s*([01])\b").unwrap()
    });
    let rewritten = FLAGS.replace_all(sql, |captures: &regex::Captures<'_>| {
        format!(
            "{} = {}",
            &captures[1],
            if &captures[2] == "1" { "TRUE" } else { "FALSE" }
        )
    });
    let mut rewritten = rewritten
        .replace(
            "datetime('now')",
            "to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')",
        )
        .replace("MAX(0,", "GREATEST(0,");
    if rewritten.contains("INSERT INTO quota_model_usage") {
        rewritten = rewritten.replace("SET requests = requests + 1, tokens = tokens + excluded.tokens", "SET requests = quota_model_usage.requests + 1, tokens = quota_model_usage.tokens + excluded.tokens");
    }
    static SUM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"COALESCE\(SUM\((tokens|amount_micros)\), 0\)").unwrap());
    SUM.replace_all(&rewritten, "CAST(COALESCE(SUM($1), 0) AS BIGINT)")
        .into_owned()
}

pub(crate) fn normalize_row(
    mut row: sqlx::any::AnyRow,
    kind: DatabaseKind,
) -> Result<sqlx::any::AnyRow, sqlx::Error> {
    use sqlx_core::any::{AnyTypeInfoKind, AnyValueKind};
    const FLAGS: &[&str] = &[
        "enabled",
        "disabled",
        "is_default",
        "list_members",
        "mcp_enabled",
        "mcp_write",
        "background",
        "cancel_requested",
        "model_bound",
        "write",
        "ok",
        "has_body",
    ];
    for (column, value) in row.columns.iter_mut().zip(&mut row.values) {
        if FLAGS.contains(&column.name.as_ref()) {
            value.kind = match &value.kind {
                AnyValueKind::SmallInt(n) => AnyValueKind::Bool(*n != 0),
                AnyValueKind::Integer(n) => AnyValueKind::Bool(*n != 0),
                AnyValueKind::BigInt(n) => AnyValueKind::Bool(*n != 0),
                _ => continue,
            };
            column.type_info.kind = AnyTypeInfoKind::Bool;
        } else if kind == DatabaseKind::MySql
            && &*column.name != "wasm"
            && let AnyValueKind::Blob(bytes) = &value.kind
        {
            let text = String::from_utf8(bytes.to_vec())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            value.kind = AnyValueKind::Text(text.into());
            column.type_info.kind = AnyTypeInfoKind::Text;
        }
    }
    Ok(row)
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

fn rewrite_mysql_sql(sql: &str) -> String {
    let mut rewritten = sql
        .replace(
            "datetime('now')",
            "DATE_FORMAT(UTC_TIMESTAMP(), '%Y-%m-%d %H:%i:%s')",
        )
        .replace("MAX(0,", "GREATEST(0,");
    if let Some(conflict) = find_ascii_case_insensitive(&rewritten, " ON CONFLICT") {
        let after_conflict = &rewritten[conflict..];
        if let Some(update) = find_ascii_case_insensitive(after_conflict, " DO UPDATE SET ") {
            let update_sql = conflict + update + " DO UPDATE SET ".len();
            rewritten.replace_range(conflict..update_sql, " ON DUPLICATE KEY UPDATE ");
            static EXCLUDED: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"(?i)\bexcluded\.([a-z_][a-z0-9_]*)").unwrap());
            rewritten = EXCLUDED.replace_all(&rewritten, "VALUES($1)").into_owned();
        } else if let Some(nothing) = find_ascii_case_insensitive(after_conflict, " DO NOTHING") {
            let end = conflict + nothing + " DO NOTHING".len();
            rewritten.replace_range(conflict..end, "");
            if let Some(insert) = find_ascii_case_insensitive(&rewritten, "INSERT INTO") {
                rewritten.replace_range(insert..insert + "INSERT INTO".len(), "INSERT IGNORE INTO");
            }
        }
    }
    static DELETE_BATCH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^DELETE FROM (requests|mcp_audit) WHERE id IN \(SELECT id FROM (?:requests|mcp_audit)( WHERE created_at < \?)? LIMIT 100\)$").unwrap()
    });
    rewritten = DELETE_BATCH
        .replace(&rewritten, "DELETE FROM $1${2} LIMIT 100")
        .into_owned();
    static SUM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"COALESCE\(SUM\((tokens|amount_micros)\), 0\)").unwrap());
    rewritten = SUM
        .replace_all(&rewritten, "CAST(COALESCE(SUM($1), 0) AS SIGNED)")
        .into_owned();
    quote_mysql_identifiers(&rewritten)
}

fn quote_mysql_identifiers(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut output = String::with_capacity(sql.len() + 8);
    let mut index = 0;
    let mut quote = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(delimiter) = quote {
            copy_next_char(sql, &mut index, &mut output);
            if byte == delimiter {
                if bytes.get(index) == Some(&delimiter) {
                    output.push(delimiter as char);
                    index += 1;
                } else {
                    quote = None;
                }
            }
            continue;
        }
        if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
            output.push(byte as char);
            index += 1;
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            let word = &sql[start..index];
            if (word.eq_ignore_ascii_case("key") && !sql[..start].ends_with("DUPLICATE "))
                || word.eq_ignore_ascii_case("write")
            {
                output.push('`');
                output.push_str(word);
                output.push('`');
            } else {
                output.push_str(word);
            }
        } else {
            copy_next_char(sql, &mut index, &mut output);
        }
    }
    output
}

fn copy_next_char(sql: &str, index: &mut usize, output: &mut String) {
    let character = sql[*index..]
        .chars()
        .next()
        .expect("index is a char boundary");
    output.push(character);
    *index += character.len_utf8();
}

fn rewrite_postgres_placeholders(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut output = String::with_capacity(sql.len() + 8);
    let mut index = 0;
    let mut bind = 0;
    let mut quote = None;
    let mut line_comment = false;
    let mut block_comment = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte >= 0x80 {
            copy_next_char(sql, &mut index, &mut output);
            continue;
        }
        if line_comment {
            output.push(byte as char);
            if byte == b'\n' {
                line_comment = false;
            }
            index += 1;
            continue;
        }
        if block_comment > 0 {
            if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                block_comment += 1;
                output.push_str("/*");
                index += 2;
            } else if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                block_comment -= 1;
                output.push_str("*/");
                index += 2;
            } else {
                output.push(byte as char);
                index += 1;
            }
            continue;
        }
        if let Some(delimiter) = quote {
            output.push(byte as char);
            index += 1;
            if byte == delimiter {
                if bytes.get(index) == Some(&delimiter) {
                    output.push(delimiter as char);
                    index += 1;
                } else {
                    quote = None;
                }
            } else if byte == b'\\' && delimiter == b'\'' && index < bytes.len() {
                copy_next_char(sql, &mut index, &mut output);
            }
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => {
                quote = Some(byte);
                output.push(byte as char);
                index += 1;
            }
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                line_comment = true;
                output.push_str("--");
                index += 2;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                block_comment = 1;
                output.push_str("/*");
                index += 2;
            }
            b'?' => {
                bind += 1;
                output.push('$');
                output.push_str(&bind.to_string());
                index += 1;
            }
            _ => {
                output.push(byte as char);
                index += 1;
            }
        }
    }
    output
}

impl<'c> Executor<'c> for &'c DatabasePool {
    type Database = Any;

    fn fetch_many<'e, 'q: 'e, E>(
        self,
        mut query: E,
    ) -> futures_util::stream::BoxStream<
        'e,
        Result<
            Either<<Any as sqlx::Database>::QueryResult, <Any as sqlx::Database>::Row>,
            sqlx::Error,
        >,
    >
    where
        'c: 'e,
        E: 'q + sqlx::Execute<'q, Any>,
    {
        let sql = translated_sql(query.sql(), self.kind).into_owned();
        let arguments = query.take_arguments();
        let persistent = query.persistent();
        let pool = self.pool.clone();
        Box::pin(async_stream::try_stream! {
            let arguments = arguments.map_err(sqlx::Error::Encode)?.unwrap_or_default();
            let statement = sqlx::query_with(sql.as_ref(), arguments).persistent(persistent);
            let mut rows = pool.fetch_many(statement);
            while let Some(row) = rows.try_next().await? {
                yield match row {
                    Either::Left(result) => Either::Left(result),
                    Either::Right(row) => Either::Right(normalize_row(row, self.kind)?),
                };
            }
        })
    }

    fn fetch_optional<'e, 'q: 'e, E>(
        self,
        mut query: E,
    ) -> futures_util::future::BoxFuture<
        'e,
        Result<Option<<Any as sqlx::Database>::Row>, sqlx::Error>,
    >
    where
        'c: 'e,
        E: 'q + sqlx::Execute<'q, Any>,
    {
        let sql = translated_sql(query.sql(), self.kind).into_owned();
        let arguments = query.take_arguments();
        let persistent = query.persistent();
        let pool = self.pool.clone();
        Box::pin(async move {
            let arguments = arguments.map_err(sqlx::Error::Encode)?.unwrap_or_default();
            let statement = sqlx::query_with(sql.as_ref(), arguments).persistent(persistent);
            pool.fetch_optional(statement)
                .await?
                .map(|row| normalize_row(row, self.kind))
                .transpose()
        })
    }

    fn prepare_with<'e, 'q: 'e>(
        self,
        sql: &'q str,
        parameters: &'e [<Any as sqlx::Database>::TypeInfo],
    ) -> futures_util::future::BoxFuture<
        'e,
        Result<<Any as sqlx::Database>::Statement<'q>, sqlx::Error>,
    >
    where
        'c: 'e,
    {
        if self.kind == DatabaseKind::Postgres {
            return Box::pin(async {
                Err(sqlx::Error::Configuration(
                    "explicit prepare is unsupported for rewritten Any SQL".into(),
                ))
            });
        }
        self.pool.prepare_with(sql, parameters)
    }

    fn describe<'e, 'q: 'e>(
        self,
        sql: &'q str,
    ) -> futures_util::future::BoxFuture<'e, Result<sqlx::Describe<Any>, sqlx::Error>>
    where
        'c: 'e,
    {
        if self.kind == DatabaseKind::Postgres {
            return Box::pin(async {
                Err(sqlx::Error::Configuration(
                    "explicit describe is unsupported for rewritten Any SQL".into(),
                ))
            });
        }
        self.pool.describe(sql)
    }
}

impl<'c> Executor<'c> for &'c mut DatabaseTransaction<'_> {
    type Database = Any;

    fn fetch_many<'e, 'q: 'e, E>(
        self,
        mut query: E,
    ) -> futures_util::stream::BoxStream<
        'e,
        Result<
            Either<<Any as sqlx::Database>::QueryResult, <Any as sqlx::Database>::Row>,
            sqlx::Error,
        >,
    >
    where
        'c: 'e,
        E: 'q + sqlx::Execute<'q, Any>,
    {
        let sql = translated_sql(query.sql(), self.kind).into_owned();
        let arguments = query.take_arguments();
        let persistent = query.persistent();
        Box::pin(async_stream::try_stream! {
            let arguments = arguments.map_err(sqlx::Error::Encode)?.unwrap_or_default();
            let statement = sqlx::query_with(sql.as_ref(), arguments).persistent(persistent);
            let mut rows = (&mut *self.transaction).fetch_many(statement);
            while let Some(row) = rows.try_next().await? {
                yield match row {
                    Either::Left(result) => Either::Left(result),
                    Either::Right(row) => Either::Right(normalize_row(row, self.kind)?),
                };
            }
        })
    }

    fn fetch_optional<'e, 'q: 'e, E>(
        self,
        mut query: E,
    ) -> futures_util::future::BoxFuture<
        'e,
        Result<Option<<Any as sqlx::Database>::Row>, sqlx::Error>,
    >
    where
        'c: 'e,
        E: 'q + sqlx::Execute<'q, Any>,
    {
        let sql = translated_sql(query.sql(), self.kind).into_owned();
        let arguments = query.take_arguments();
        let persistent = query.persistent();
        Box::pin(async move {
            let arguments = arguments.map_err(sqlx::Error::Encode)?.unwrap_or_default();
            let statement = sqlx::query_with(sql.as_ref(), arguments).persistent(persistent);
            (&mut *self.transaction)
                .fetch_optional(statement)
                .await?
                .map(|row| normalize_row(row, self.kind))
                .transpose()
        })
    }

    fn prepare_with<'e, 'q: 'e>(
        self,
        sql: &'q str,
        parameters: &'e [<Any as sqlx::Database>::TypeInfo],
    ) -> futures_util::future::BoxFuture<
        'e,
        Result<<Any as sqlx::Database>::Statement<'q>, sqlx::Error>,
    >
    where
        'c: 'e,
    {
        if self.kind == DatabaseKind::Postgres {
            return Box::pin(async {
                Err(sqlx::Error::Configuration(
                    "explicit prepare is unsupported for rewritten Any SQL".into(),
                ))
            });
        }
        (&mut *self.transaction).prepare_with(sql, parameters)
    }

    fn describe<'e, 'q: 'e>(
        self,
        sql: &'q str,
    ) -> futures_util::future::BoxFuture<'e, Result<sqlx::Describe<Any>, sqlx::Error>>
    where
        'c: 'e,
    {
        if self.kind == DatabaseKind::Postgres {
            return Box::pin(async {
                Err(sqlx::Error::Configuration(
                    "explicit describe is unsupported for rewritten Any SQL".into(),
                ))
            });
        }
        (&mut *self.transaction).describe(sql)
    }
}

#[cfg(test)]
mod tests {
    use super::{DatabaseKind, rewrite_mysql_sql, rewrite_postgres_placeholders};

    #[test]
    fn database_kind_selects_the_supported_sqlx_url_schemes() {
        assert_eq!(
            DatabaseKind::from_url("sqlite://./sepia.db").unwrap(),
            DatabaseKind::Sqlite
        );
        assert_eq!(
            DatabaseKind::from_url("postgres://localhost/sepia").unwrap(),
            DatabaseKind::Postgres
        );
        assert_eq!(
            DatabaseKind::from_url("postgresql://localhost/sepia").unwrap(),
            DatabaseKind::Postgres
        );
        assert_eq!(
            DatabaseKind::from_url("mysql://localhost/sepia").unwrap(),
            DatabaseKind::MySql
        );
    }

    #[test]
    fn database_kind_rejects_unknown_or_missing_schemes() {
        assert!(DatabaseKind::from_url("redis://localhost/0").is_err());
        assert!(DatabaseKind::from_url("sepia.db").is_err());
    }

    #[test]
    fn postgres_placeholders_are_numbered_without_touching_quoted_text_or_comments() {
        assert_eq!(
            rewrite_postgres_placeholders(
                "SELECT '?' literal, name FROM providers WHERE id = ? AND name = ? -- ?\n"
            ),
            "SELECT '?' literal, name FROM providers WHERE id = $1 AND name = $2 -- ?\n"
        );
    }
    #[test]
    fn mysql_upserts_and_reserved_columns_are_translated() {
        assert_eq!(
            rewrite_mysql_sql(
                "INSERT INTO workspace_settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value"
            ),
            "INSERT INTO workspace_settings (`key`, value) VALUES (?, ?) ON DUPLICATE KEY UPDATE value = VALUES(value)"
        );
    }
}
