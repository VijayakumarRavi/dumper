use crate::database::{BackupStats, DatabaseAdapter, DatabaseMeta, RestoreOptions, RestoreStats};
use crate::error::DumperError;
use crate::stream::decoder::StreamDecoder;
use crate::stream::encoder::StreamEncoder;
use crate::stream::format::*;
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::prelude::*;
use mysql_async::{Column, Conn, Opts, Pool};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum MysqlValue {
    Null,
    String(String),
    Bytes(Vec<u8>),
}

/// Determines if a MySQL column contains binary data rather than text.
/// In MySQL wire protocol, charset 63 is the 'binary' collation (used by BINARY, VARBINARY,
/// BLOB, TINYBLOB, MEDIUMBLOB, LONGBLOB, and GEOMETRY).
/// Note: TEXT types share MYSQL_TYPE_BLOB with BLOB, but have a non-binary character_set (e.g. utf8mb4).
pub fn is_binary_column(col: &Column) -> bool {
    let is_blob_type = matches!(
        col.column_type(),
        ColumnType::MYSQL_TYPE_BLOB
            | ColumnType::MYSQL_TYPE_TINY_BLOB
            | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
            | ColumnType::MYSQL_TYPE_LONG_BLOB
    );
    let has_binary_flag = col.flags().contains(ColumnFlags::BINARY_FLAG);
    let is_binary_charset = col.character_set() == 63;
    let is_geometry = col.column_type() == ColumnType::MYSQL_TYPE_GEOMETRY;

    is_geometry || (is_blob_type && is_binary_charset) || (has_binary_flag && is_binary_charset)
}

pub fn find_binary_columns(columns: &[Column]) -> HashSet<usize> {
    columns
        .iter()
        .enumerate()
        .filter(|(_, col)| is_binary_column(col))
        .map(|(i, _)| i)
        .collect()
}

/// Escapes a string for safe inclusion in a MySQL string literal enclosed in single quotes.
pub fn escape_mysql_string(s: &str) -> String {
    let mut escaped = String::with_capacity(s.len() + 2);
    escaped.push('\'');
    for c in s.chars() {
        match c {
            '\0' => escaped.push_str("\\0"),
            '\'' => escaped.push_str("\\'"),
            '\"' => escaped.push_str("\\\""),
            '\x08' => escaped.push_str("\\b"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\x1A' => escaped.push_str("\\Z"),
            '\\' => escaped.push_str("\\\\"),
            _ => escaped.push(c),
        }
    }
    escaped.push('\'');
    escaped
}

/// Quotes an identifier (table name, column name, etc.) using backticks with internal backticks escaped.
pub fn quote_mysql_identifier(id: &str) -> String {
    format!("`{}`", id.replace('`', "``"))
}

pub struct MysqlAdapter {
    url: String,
}

impl MysqlAdapter {
    pub fn new(url: &str) -> Self {
        // Translate standard MySQL URL parameters (e.g. Aiven, AWS RDS) to mysql_async equivalents
        let normalized = url
            .replace("ssl-mode=REQUIRED", "require_ssl=true&verify_ca=false")
            .replace("ssl-mode=required", "require_ssl=true&verify_ca=false")
            .replace("ssl-mode=DISABLED", "require_ssl=false")
            .replace("ssl-mode=disabled", "require_ssl=false")
            .replace("ssl-mode=VERIFY_CA", "require_ssl=true&verify_ca=true")
            .replace("ssl-mode=verify-ca", "require_ssl=true&verify_ca=true")
            .replace(
                "ssl-mode=VERIFY_IDENTITY",
                "require_ssl=true&verify_ca=true&verify_identity=true",
            )
            .replace(
                "ssl-mode=verify-full",
                "require_ssl=true&verify_ca=true&verify_identity=true",
            )
            .replace("ssl_mode=REQUIRED", "require_ssl=true&verify_ca=false")
            .replace("ssl_mode=required", "require_ssl=true&verify_ca=false")
            .replace("sslmode=require", "require_ssl=true&verify_ca=false");
        Self { url: normalized }
    }

    async fn get_conn(&self) -> Result<Conn, DumperError> {
        let opts = Opts::from_url(&self.url)
            .map_err(|e| DumperError::Database(format!("Invalid MySQL connection URL: {}", e)))?;
        let pool = Pool::new(opts);
        let conn = pool
            .get_conn()
            .await
            .map_err(|e| DumperError::Database(format!("MySQL connection failed: {}", e)))?;
        Ok(conn)
    }
}

impl DatabaseAdapter for MysqlAdapter {
    async fn inspect(&self) -> Result<DatabaseMeta, DumperError> {
        let mut conn = self.get_conn().await?;

        let version: String = conn
            .query_first("SELECT VERSION()")
            .await
            .map_err(|e| DumperError::Database(e.to_string()))?
            .unwrap_or_else(|| "Unknown MySQL".into());

        let database: String = conn
            .query_first("SELECT DATABASE()")
            .await
            .map_err(|e| DumperError::Database(e.to_string()))?
            .unwrap_or_else(|| "default".into());

        let tables: Vec<String> = conn
            .query_map(
                "SELECT table_name FROM information_schema.tables \
                 WHERE table_schema = DATABASE() AND table_type = 'BASE TABLE' \
                 ORDER BY table_name",
                |table_name: String| table_name,
            )
            .await
            .map_err(|e| DumperError::Database(e.to_string()))?;

        let table_names = tables.into_iter().map(|t| (database.clone(), t)).collect();

        Ok(DatabaseMeta {
            engine: "mysql".into(),
            database,
            server_version: version,
            table_names,
        })
    }

    async fn backup<W: AsyncWrite + Unpin + Send>(
        &self,
        encoder: &mut StreamEncoder<W>,
    ) -> Result<BackupStats, DumperError> {
        let mut conn = self.get_conn().await?;

        // Consistent snapshot via REPEATABLE READ
        conn.query_drop("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ;")
            .await
            .map_err(|e| DumperError::Database(e.to_string()))?;
        conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT;")
            .await
            .map_err(|e| DumperError::Database(e.to_string()))?;

        let meta = self.inspect().await?;

        // 1. Header
        let header = StreamHeader {
            version: STREAM_VERSION,
            engine: meta.engine.clone(),
            database: meta.database.clone(),
            server_version: meta.server_version.clone(),
            dumper_version: crate::VERSION.into(),
            start_time: jiff::Timestamp::now().as_second(),
        };
        encoder.write_record(&StreamRecord::Header(header)).await?;

        // 2. Tables & Schema
        let mut tables_backed_up = 0;
        let mut total_rows = 0u64;

        for (db, table) in &meta.table_names {
            // Get CREATE TABLE statement
            let show_create_query = format!("SHOW CREATE TABLE {}", quote_mysql_identifier(table));
            let show_row: (String, String) = conn
                .query_first(&show_create_query)
                .await
                .map_err(|e| {
                    DumperError::Database(format!(
                        "Failed to query schema for table '{}': {}",
                        table, e
                    ))
                })?
                .ok_or_else(|| {
                    DumperError::Database(format!("Table '{}' definition not found", table))
                })?;

            let create_sql = format!("{};", show_row.1);

            let cols_query = format!(
                "SELECT column_name FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = {} AND extra NOT LIKE '%VIRTUAL GENERATED%' AND extra NOT LIKE '%STORED GENERATED%' AND extra NOT LIKE '%PERSISTENT GENERATED%' ORDER BY ordinal_position",
                escape_mysql_string(table)
            );
            let col_names: Vec<String> =
                conn.query_map(&cols_query, |c: String| c)
                    .await
                    .map_err(|e| {
                        DumperError::Database(format!(
                            "Failed to query columns for table '{}': {}",
                            table, e
                        ))
                    })?;
            let columns = col_names
                .iter()
                .map(|c| TableColumnMeta {
                    name: c.clone(),
                    data_type: "".into(),
                    is_nullable: true,
                    default_val: None,
                })
                .collect();

            encoder
                .write_record(&StreamRecord::TableSchema(TableSchemaRecord {
                    schema_name: db.clone(),
                    table_name: table.clone(),
                    columns,
                    create_sql,
                }))
                .await?;

            // Stream rows as chunked JSON/TSV data
            let select_query = if col_names.is_empty() {
                format!("SELECT * FROM {}", quote_mysql_identifier(table))
            } else {
                let quoted_cols = col_names
                    .iter()
                    .map(|c| quote_mysql_identifier(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "SELECT {} FROM {}",
                    quoted_cols,
                    quote_mysql_identifier(table)
                )
            };

            let mut result_stream = conn
                .query_iter(&select_query)
                .await
                .map_err(|e| DumperError::Database(e.to_string()))?;

            // TableDataSlice serializes its byte buffer as a JSON array of integers.
            // Each inner byte uses at most four outer bytes, including the comma.
            // Leave room below the frame limit and keep ordinary slices small.
            const BATCH_BYTES: usize = 1024 * 1024;
            let mut batch = Vec::new();
            let mut batch_rows = 0;
            let mut slice_seq = 0u64;
            let mut binary_cols: Option<HashSet<usize>> = None;

            while let Some(row) = result_stream.next().await.map_err(|e| {
                DumperError::Database(format!("MySQL stream error on table '{}': {}", table, e))
            })? {
                let binary_indices =
                    binary_cols.get_or_insert_with(|| find_binary_columns(row.columns_ref()));

                let mut row_values = Vec::new();
                for col_idx in 0..row.len() {
                    let val: mysql_async::Value = row.get(col_idx).ok_or_else(|| {
                        DumperError::Database(format!(
                            "Failed to get value for column index {} in table '{}'",
                            col_idx, table
                        ))
                    })?;
                    let mval = match val {
                        mysql_async::Value::NULL => MysqlValue::Null,
                        mysql_async::Value::Bytes(b) => {
                            if binary_indices.contains(&col_idx) {
                                MysqlValue::Bytes(b)
                            } else {
                                MysqlValue::String(String::from_utf8_lossy(&b).into_owned())
                            }
                        }
                        mysql_async::Value::Int(i) => MysqlValue::String(i.to_string()),
                        mysql_async::Value::UInt(u) => MysqlValue::String(u.to_string()),
                        mysql_async::Value::Float(f) => MysqlValue::String(f.to_string()),
                        mysql_async::Value::Double(d) => MysqlValue::String(d.to_string()),
                        mysql_async::Value::Date(y, m, d, h, i, s, u) => {
                            let mut dt = format!("{:04}-{:02}-{:02}", y, m, d);
                            if h != 0 || i != 0 || s != 0 || u != 0 {
                                dt.push_str(&format!(" {:02}:{:02}:{:02}", h, i, s));
                                if u != 0 {
                                    dt.push_str(&format!(".{:06}", u));
                                }
                            }
                            MysqlValue::String(dt)
                        }
                        mysql_async::Value::Time(is_neg, d, h, m, s, u) => {
                            let sign = if is_neg { "-" } else { "" };
                            let hours = h as u32 + d * 24;
                            let mut t = format!("{}{:02}:{:02}:{:02}", sign, hours, m, s);
                            if u != 0 {
                                t.push_str(&format!(".{:06}", u));
                            }
                            MysqlValue::String(t)
                        }
                    };
                    row_values.push(mval);
                }
                let row = serde_json::to_vec(&row_values)?;
                if batch_rows > 0
                    && (batch_rows >= 1000 || batch.len() + row.len() + 2 > BATCH_BYTES)
                {
                    batch.push(b']');
                    slice_seq += 1;
                    encoder
                        .write_record(&StreamRecord::TableDataSlice(TableDataSliceRecord {
                            schema_name: db.clone(),
                            table_name: table.clone(),
                            slice_seq,
                            is_last: false,
                            data: std::mem::take(&mut batch),
                        }))
                        .await?;
                    batch_rows = 0;
                }

                // A large individual row gets its own frame. The encoder checks
                // its actual serialized size against the format's maximum.
                batch.push(if batch_rows == 0 { b'[' } else { b',' });
                batch.extend_from_slice(&row);
                batch_rows += 1;
                total_rows += 1;
            }

            if batch_rows > 0 {
                batch.push(b']');
                slice_seq += 1;
                encoder
                    .write_record(&StreamRecord::TableDataSlice(TableDataSliceRecord {
                        schema_name: db.clone(),
                        table_name: table.clone(),
                        slice_seq,
                        is_last: false,
                        data: batch,
                    }))
                    .await?;
            }

            // End slice
            encoder
                .write_record(&StreamRecord::TableDataSlice(TableDataSliceRecord {
                    schema_name: db.clone(),
                    table_name: table.clone(),
                    slice_seq: slice_seq + 1,
                    is_last: true,
                    data: Vec::new(),
                }))
                .await?;

            tables_backed_up += 1;
        }

        // 3. Views
        let views: Vec<(String, String)> = conn
            .query_map(
                "SELECT table_name, view_definition FROM information_schema.views \
                 WHERE table_schema = DATABASE()",
                |(t, v): (String, String)| (t, v),
            )
            .await
            .map_err(|e| DumperError::Database(format!("Failed to query MySQL views: {}", e)))?;

        for (vname, vdef) in views {
            let sql = format!(
                "CREATE OR REPLACE VIEW {} AS {};",
                quote_mysql_identifier(&vname),
                vdef
            );
            encoder
                .write_record(&StreamRecord::Routine(RoutineRecord {
                    schema_name: meta.database.clone(),
                    name: vname,
                    routine_type: "VIEW".into(),
                    sql,
                }))
                .await?;
        }

        // 4. Triggers
        let triggers: Result<Vec<(String, String)>, DumperError> = conn
            .query_map("SHOW TRIGGERS", |mut row: mysql_async::Row| {
                let stmt = row.take::<String, _>("Statement").ok_or_else(|| {
                    DumperError::Database(
                        "Missing 'Statement' column in SHOW TRIGGERS result".into(),
                    )
                })?;
                let trigger = row.take::<String, _>("Trigger").ok_or_else(|| {
                    DumperError::Database("Missing 'Trigger' column in SHOW TRIGGERS result".into())
                })?;
                let timing = row.take::<String, _>("Timing").ok_or_else(|| {
                    DumperError::Database("Missing 'Timing' column in SHOW TRIGGERS result".into())
                })?;
                let event = row.take::<String, _>("Event").ok_or_else(|| {
                    DumperError::Database("Missing 'Event' column in SHOW TRIGGERS result".into())
                })?;
                let table = row.take::<String, _>("Table").ok_or_else(|| {
                    DumperError::Database("Missing 'Table' column in SHOW TRIGGERS result".into())
                })?;

                let sql = format!(
                    "CREATE TRIGGER {} {} {} ON {} FOR EACH ROW {}",
                    quote_mysql_identifier(&trigger),
                    timing,
                    event,
                    quote_mysql_identifier(&table),
                    stmt
                );
                Ok((trigger, sql))
            })
            .await
            .map_err(|e| DumperError::Database(format!("Failed to query MySQL triggers: {}", e)))?
            .into_iter()
            .collect();
        let triggers = triggers?;

        for (trig_name, trig_sql) in triggers {
            encoder
                .write_record(&StreamRecord::PostData(PostDataRecord {
                    schema_name: meta.database.clone(),
                    table_name: "".into(),
                    name: trig_name,
                    sql: format!("{};", trig_sql),
                }))
                .await?;
        }

        // 5. Routines (Procedures and Functions)
        let procs: Result<Vec<String>, DumperError> = conn
            .query_map(
                "SHOW PROCEDURE STATUS WHERE Db = DATABASE()",
                |mut row: mysql_async::Row| {
                    row.take("Name").ok_or_else(|| {
                        DumperError::Database(
                            "Missing 'Name' column in SHOW PROCEDURE STATUS result".into(),
                        )
                    })
                },
            )
            .await
            .map_err(|e| DumperError::Database(format!("Failed to query MySQL procedures: {}", e)))?
            .into_iter()
            .collect();
        let procs = procs?;

        for p in procs {
            let q = format!("SHOW CREATE PROCEDURE {}", quote_mysql_identifier(&p));
            let row = conn
                .query_first::<mysql_async::Row, _>(&q)
                .await
                .map_err(|e| {
                    DumperError::Database(format!("Failed to query procedure '{}': {}", p, e))
                })?;
            if let Some(mut row) = row {
                if let Some(def) = row.take("Create Procedure") {
                    let def: String = def;
                    encoder
                        .write_record(&StreamRecord::Routine(RoutineRecord {
                            schema_name: meta.database.clone(),
                            name: p.clone(),
                            routine_type: "PROCEDURE".into(),
                            sql: format!("{};", def),
                        }))
                        .await?;
                }
            }
        }

        let funcs: Result<Vec<String>, DumperError> = conn
            .query_map(
                "SHOW FUNCTION STATUS WHERE Db = DATABASE()",
                |mut row: mysql_async::Row| {
                    row.take("Name").ok_or_else(|| {
                        DumperError::Database(
                            "Missing 'Name' column in SHOW FUNCTION STATUS result".into(),
                        )
                    })
                },
            )
            .await
            .map_err(|e| DumperError::Database(format!("Failed to query MySQL functions: {}", e)))?
            .into_iter()
            .collect();
        let funcs = funcs?;

        for f in funcs {
            let q = format!("SHOW CREATE FUNCTION {}", quote_mysql_identifier(&f));
            let row = conn
                .query_first::<mysql_async::Row, _>(&q)
                .await
                .map_err(|e| {
                    DumperError::Database(format!("Failed to query function '{}': {}", f, e))
                })?;
            if let Some(mut row) = row {
                if let Some(def) = row.take("Create Function") {
                    let def: String = def;
                    encoder
                        .write_record(&StreamRecord::Routine(RoutineRecord {
                            schema_name: meta.database.clone(),
                            name: f.clone(),
                            routine_type: "FUNCTION".into(),
                            sql: format!("{};", def),
                        }))
                        .await?;
                }
            }
        }

        let _ = conn.query_drop("COMMIT;").await;

        Ok(BackupStats {
            engine: meta.engine,
            database: meta.database,
            server_version: meta.server_version,
            tables_backed_up,
            rows_backed_up: total_rows,
            logical_bytes: encoder.bytes_written(),
        })
    }

    async fn restore<R: AsyncRead + Unpin + Send>(
        &self,
        decoder: &mut StreamDecoder<R>,
        options: &RestoreOptions,
    ) -> Result<RestoreStats, DumperError> {
        let mut conn = self.get_conn().await?;

        // Disable integrity checks for restore
        conn.query_drop("SET FOREIGN_KEY_CHECKS = 0; SET UNIQUE_CHECKS = 0; SET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO,ANSI_QUOTES';")
            .await
            .map_err(|e| DumperError::Restore(format!("Failed to set restore session variables: {}", e)))?;

        let mut tables_restored = 0;
        let mut records_processed = 0u64;
        let mut table_columns_cache: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();

        while let Some(record) = decoder.read_next_record().await? {
            records_processed += 1;
            match record {
                StreamRecord::Header(h) => {
                    if h.engine != "mysql" && h.engine != "mariadb" {
                        return Err(DumperError::Restore(format!(
                            "Cannot restore a '{}' backup into a MySQL target database",
                            h.engine
                        )));
                    }
                }
                StreamRecord::TableSchema(s) => {
                    if options.drop_existing {
                        let drop_sql = format!(
                            "DROP TABLE IF EXISTS {};",
                            quote_mysql_identifier(&s.table_name)
                        );
                        let _ = conn.query_drop(&drop_sql).await;
                    }
                    conn.query_drop(&s.create_sql).await.map_err(|e| {
                        DumperError::Restore(format!(
                            "Failed to create table {}: {}",
                            s.table_name, e
                        ))
                    })?;

                    table_columns_cache.remove(&s.table_name);
                    if !s.columns.is_empty() {
                        let col_names = s
                            .columns
                            .iter()
                            .map(|c| quote_mysql_identifier(&c.name))
                            .collect::<Vec<_>>()
                            .join(", ");
                        table_columns_cache.insert(s.table_name.clone(), col_names);
                    }

                    tables_restored += 1;
                }
                StreamRecord::TableDataSlice(d) => {
                    if !d.data.is_empty() {
                        let batch_rows: Vec<Vec<MysqlValue>> = serde_json::from_slice(&d.data)?;

                        let col_names = match table_columns_cache.get(&d.table_name) {
                            Some(cols) => cols.clone(),
                            None => {
                                let cols_query = format!(
                                    "SELECT column_name FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = {} AND extra NOT LIKE '%VIRTUAL GENERATED%' AND extra NOT LIKE '%STORED GENERATED%' AND extra NOT LIKE '%PERSISTENT GENERATED%' ORDER BY ordinal_position",
                                    escape_mysql_string(&d.table_name)
                                );
                                let cols: Vec<String> = conn
                                    .query_map(&cols_query, |c: String| quote_mysql_identifier(&c))
                                    .await
                                    .map_err(|e| {
                                        DumperError::Restore(format!(
                                            "Failed to query columns for table '{}': {}",
                                            d.table_name, e
                                        ))
                                    })?;
                                let cols_str = cols.join(", ");
                                table_columns_cache.insert(d.table_name.clone(), cols_str.clone());
                                cols_str
                            }
                        };

                        let insert_prefix = if col_names.is_empty() {
                            format!(
                                "INSERT INTO {} VALUES",
                                quote_mysql_identifier(&d.table_name)
                            )
                        } else {
                            format!(
                                "INSERT INTO {} ({}) VALUES",
                                quote_mysql_identifier(&d.table_name),
                                col_names
                            )
                        };

                        // Wrap batch slice in a transaction for atomicity and high insert throughput
                        conn.query_drop("START TRANSACTION;").await.map_err(|e| {
                            DumperError::Restore(format!("Failed to start transaction: {}", e))
                        })?;

                        const MYSQL_INSERT_BATCH_SIZE: usize = 200;
                        for chunk in batch_rows.chunks(MYSQL_INSERT_BATCH_SIZE) {
                            let mut values_clauses = Vec::with_capacity(chunk.len());
                            for row in chunk {
                                let values_str = row
                                    .iter()
                                    .map(|val| match val {
                                        MysqlValue::String(v) => escape_mysql_string(v),
                                        MysqlValue::Bytes(b) => format!("X'{}'", hex::encode(b)),
                                        MysqlValue::Null => "NULL".into(),
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                values_clauses.push(format!("({})", values_str));
                            }
                            let insert_sql =
                                format!("{} {};", insert_prefix, values_clauses.join(", "));
                            if let Err(e) = conn.query_drop(&insert_sql).await {
                                let _ = conn.query_drop("ROLLBACK;").await;
                                return Err(DumperError::Restore(format!(
                                    "Failed to insert row into table '{}': {}",
                                    d.table_name, e
                                )));
                            }
                        }

                        if let Err(e) = conn.query_drop("COMMIT;").await {
                            let _ = conn.query_drop("ROLLBACK;").await;
                            return Err(DumperError::Restore(format!(
                                "Failed to commit transaction for table '{}': {}",
                                d.table_name, e
                            )));
                        }
                    }
                }
                StreamRecord::PostData(p) => {
                    if options.drop_existing && !p.name.is_empty() {
                        let drop_sql = format!(
                            "DROP TRIGGER IF EXISTS {};",
                            quote_mysql_identifier(&p.name)
                        );
                        let _ = conn.query_drop(&drop_sql).await;
                    }
                    conn.query_drop(&p.sql).await.map_err(|e| {
                        DumperError::Restore(format!("Failed to execute post-data in MySQL: {}", e))
                    })?;
                }
                StreamRecord::Routine(r) => {
                    if options.drop_existing {
                        let drop_sql = match r.routine_type.as_str() {
                            "PROCEDURE" => {
                                format!(
                                    "DROP PROCEDURE IF EXISTS {};",
                                    quote_mysql_identifier(&r.name)
                                )
                            }
                            "FUNCTION" => {
                                format!(
                                    "DROP FUNCTION IF EXISTS {};",
                                    quote_mysql_identifier(&r.name)
                                )
                            }
                            "VIEW" => {
                                format!("DROP VIEW IF EXISTS {};", quote_mysql_identifier(&r.name))
                            }
                            _ => String::new(),
                        };
                        if !drop_sql.is_empty() {
                            let _ = conn.query_drop(&drop_sql).await;
                        }
                    }
                    conn.query_drop(&r.sql).await.map_err(|e| {
                        DumperError::Restore(format!(
                            "Failed to create routine/view '{}' in MySQL: {}",
                            r.name, e
                        ))
                    })?;
                }
                StreamRecord::Trailer(_) => break,
                _ => {}
            }
        }

        Ok(RestoreStats {
            tables_restored,
            records_processed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_mysql_string_basic() {
        assert_eq!(escape_mysql_string("simple"), "'simple'");
        assert_eq!(escape_mysql_string(""), "''");
    }

    #[test]
    fn test_escape_mysql_string_special_chars() {
        assert_eq!(escape_mysql_string("O'Reilly"), "'O\\'Reilly'");
        assert_eq!(escape_mysql_string(r#"say "hello""#), r#"'say \"hello\"'"#);
        assert_eq!(
            escape_mysql_string(r"C:\Program Files"),
            r"'C:\\Program Files'"
        );
        assert_eq!(
            escape_mysql_string("line1\nline2\rline3\ttab"),
            "'line1\\nline2\\rline3\\ttab'"
        );
        assert_eq!(escape_mysql_string("null\0byte"), "'null\\0byte'");
        assert_eq!(escape_mysql_string("ctrl\x1Az"), "'ctrl\\Zz'");
        assert_eq!(escape_mysql_string("back\x08space"), "'back\\bspace'");
    }

    #[test]
    fn test_quote_mysql_identifier() {
        assert_eq!(quote_mysql_identifier("users"), "`users`");
        assert_eq!(quote_mysql_identifier("user`name"), "`user``name`");
        assert_eq!(quote_mysql_identifier("a`b`c"), "`a``b``c`");
    }

    #[test]
    fn test_mysql_url_ssl_mode_normalization() {
        let adapter = MysqlAdapter::new("mysql://user:pass@host:3306/db?ssl-mode=REQUIRED");
        assert_eq!(
            adapter.url,
            "mysql://user:pass@host:3306/db?require_ssl=true&verify_ca=false"
        );
    }
}
