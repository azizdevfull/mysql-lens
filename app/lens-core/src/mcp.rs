//! MCP server: lets AI assistants (Claude Code, Cursor, VS Code, Zed …) use the
//! connections saved in the app, within limits the user sets.
//!
//! - Listens on 127.0.0.1 only and requires a bearer token.
//! - Each connection is off, read-only or read-write for AI. Read queries run inside
//!   `START TRANSACTION READ ONLY` (the server rejects writes) and are rolled back.
//! - Every write is shown to the user by the host (the app) and runs only if approved.
//!
//! Transport: MCP "Streamable HTTP" with plain JSON responses (no server-sent events).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as J};

use crate::engine::Engine;
use crate::error::{msg, Result};
use crate::splitter::split_sql;
use crate::types::{Connection, ResultSet};
use crate::data_import::{self, ImportPlan, Mapping, NewColumn, SourceOptions};
use crate::export::Format;
use crate::value::qid;

/// Protocol versions this server speaks, newest first.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Largest request body accepted.
const MAX_BODY: usize = 1024 * 1024;
/// Longest text kept per cell in results sent to the AI.
const MAX_CELL_CHARS: usize = 2000;

/* ----------------------------- settings ----------------------------- */

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    #[default]
    Off,
    Read,
    Write,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub token: String,
    /// Access per connection id; connections not listed are off.
    #[serde(default)]
    pub access: HashMap<String, Access>,
    #[serde(default = "default_rows")]
    pub max_rows: usize,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// Folder the export tool writes to; empty means the host's default.
    #[serde(default)]
    pub export_dir: String,
}

fn default_port() -> u16 {
    7421
}
fn default_rows() -> usize {
    200
}
fn default_timeout() -> u64 {
    30
}

impl Default for McpSettings {
    fn default() -> Self {
        Self { enabled: false, port: default_port(), token: new_token(), access: HashMap::new(), max_rows: default_rows(), timeout_secs: default_timeout(), export_dir: String::new() }
    }
}

/// A random 64-character token.
pub fn new_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

pub struct McpSettingsStore {
    path: PathBuf,
}

impl McpSettingsStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Saved settings, or defaults (off, with a fresh token) when there are none.
    pub fn load(&self) -> McpSettings {
        let mut s: McpSettings = std::fs::read_to_string(&self.path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        if s.token.len() < 32 {
            s.token = new_token();
        }
        s
    }

    pub fn save(&self, s: &McpSettings) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(s)?)?;
        std::fs::rename(tmp, &self.path)?;
        Ok(())
    }
}

/* ----------------------------- host ----------------------------- */

/// A write the AI wants to run, shown to the user for approval.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    pub id: String,
    pub client: String,
    pub conn_id: String,
    pub conn_name: String,
    pub db: Option<String>,
    pub statements: Vec<String>,
    /// What the request does beyond the SQL shown, such as the file an import reads.
    pub note: Option<String>,
}

/// What the AI did, for the history and the activity list.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    pub client: String,
    pub tool: String,
    pub conn_id: String,
    pub conn_name: String,
    pub db: Option<String>,
    pub sql: String,
    pub ok: bool,
    pub error: Option<String>,
    pub ms: u64,
}

/// The app side: asks the user about writes and records what happened.
#[async_trait::async_trait]
pub trait McpHost: Send + Sync {
    /// True when the user allowed the write.
    async fn approve(&self, request: Approval) -> bool;
    fn activity(&self, activity: &Activity, results: &[ResultSet]);
    /// Where exports go when the settings name no folder.
    fn export_dir(&self) -> PathBuf {
        std::env::temp_dir().join("MySQL Lens exports")
    }
}

/* ----------------------------- read-only check ----------------------------- */

/// Why `sql` may not run as a read query, or None when it is one plain read statement.
pub fn read_only_problem(sql: &str) -> Option<String> {
    let statements = split_sql(sql);
    if statements.len() != 1 {
        return Some(format!("Send exactly one statement (got {}).", statements.len()));
    }
    let text = strip_comments(&statements[0].sql);
    let first = text.split(|c: char| !c.is_ascii_alphabetic()).find(|w| !w.is_empty()).unwrap_or("").to_ascii_lowercase();
    if !matches!(first.as_str(), "select" | "show" | "describe" | "desc" | "explain" | "with" | "table" | "values") {
        return Some(format!("`{}` is not a read statement. Use the execute tool to change data.", first.to_uppercase()));
    }
    // Keywords inside string literals (e.g. 'for update') do not count.
    let lower = blank_strings(&text).to_ascii_lowercase();
    let squashed: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    for bad in ["into outfile", "into dumpfile", "for update", "lock in share mode", "for share"] {
        if squashed.contains(bad) {
            return Some(format!("`{}` is not allowed in a read query.", bad.to_uppercase()));
        }
    }
    None
}

/// Replaces the contents of '…' and "…" literals with nothing, keeping identifiers.
fn blank_strings(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars();
    while let Some(c) = chars.next() {
        if c == '\'' || c == '"' {
            out.push(c);
            while let Some(n) = chars.next() {
                if n == '\\' {
                    chars.next();
                } else if n == c {
                    out.push(c);
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The SQL without comments (`--`, `#`, `/* */`), keeping strings intact.
fn strip_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => {
                quote = Some(c);
                out.push(c);
            }
            '#' => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        break;
                    }
                }
                out.push(' ');
            }
            '-' if chars.peek() == Some(&'-') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        break;
                    }
                }
                out.push(' ');
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

/* ----------------------------- server ----------------------------- */

pub struct McpServer {
    engine: Arc<Engine>,
    settings: RwLock<McpSettings>,
    host: Arc<dyn McpHost>,
    /// Client name per session id (from `initialize`).
    sessions: Mutex<HashMap<String, String>>,
}

/// A tool call that failed in a way the AI should see (not a protocol error).
struct ToolError(String);

impl From<crate::error::LensError> for ToolError {
    fn from(e: crate::error::LensError) -> Self {
        ToolError(e.to_string())
    }
}

type ToolResult = std::result::Result<J, ToolError>;

impl McpServer {
    pub fn new(engine: Arc<Engine>, settings: McpSettings, host: Arc<dyn McpHost>) -> Arc<Self> {
        Arc::new(Self { engine, settings: RwLock::new(settings), host, sessions: Mutex::new(HashMap::new()) })
    }

    /// New permissions, limits or token take effect for the next request.
    pub fn update_settings(&self, s: McpSettings) {
        *self.settings.write().unwrap() = s;
    }

    fn settings(&self) -> McpSettings {
        self.settings.read().unwrap().clone()
    }

    /// Handles one JSON-RPC message. Returns the response (None for notifications)
    /// and, for `initialize`, the new session id.
    pub async fn handle(&self, message: &J, session: Option<&str>) -> (Option<J>, Option<String>) {
        let id = message.get("id").cloned();
        let method = message.get("method").and_then(J::as_str).unwrap_or("");
        let params = message.get("params").cloned().unwrap_or(J::Null);
        let Some(id) = id else {
            return (None, None); // notification (e.g. notifications/initialized)
        };
        let reply = |result: std::result::Result<J, (i64, String)>| match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id.clone(), "result": r }),
            Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id.clone(), "error": { "code": code, "message": message } }),
        };
        match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(J::as_str).unwrap_or("");
                let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(PROTOCOL_VERSIONS[0]);
                let client = params.pointer("/clientInfo/name").and_then(J::as_str).unwrap_or("AI assistant").to_string();
                let sid = uuid::Uuid::new_v4().simple().to_string();
                self.sessions.lock().unwrap().insert(sid.clone(), client);
                let result = json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "mysql-lens", "title": "MySQL Lens", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Use list_connections first. Only connections the user enabled for AI are available. Read with `query`; change data with `execute` (the user approves each write in MySQL Lens). Prefer describe_table before writing SQL against a table. A connection can hold several databases: call list_databases to see them all, defaultDatabase is only the one used when none is given. Use `export` to save a full result (no row limit) to a CSV, TSV, JSON, SQL, Markdown or Excel file, and `import` to load a CSV, JSON, Excel or .sql file (the user approves it like any write)."
                });
                (Some(reply(Ok(result))), Some(sid))
            }
            "ping" => (Some(reply(Ok(json!({})))), None),
            "tools/list" => (Some(reply(Ok(json!({ "tools": tools() })))), None),
            "tools/call" => {
                let name = params.get("name").and_then(J::as_str).unwrap_or("").to_string();
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let client = session.and_then(|s| self.sessions.lock().unwrap().get(s).cloned()).unwrap_or_else(|| "AI assistant".into());
                let out = match self.call(&name, &args, &client).await {
                    Ok(v) => json!({ "content": [{ "type": "text", "text": text_of(&v) }], "structuredContent": v, "isError": false }),
                    Err(ToolError(e)) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
                };
                (Some(reply(Ok(out))), None)
            }
            _ => (Some(reply(Err((-32601, format!("Method not found: {method}"))))), None),
        }
    }

    pub fn end_session(&self, session: &str) {
        self.sessions.lock().unwrap().remove(session);
    }

    /* ----------------------------- tools ----------------------------- */

    async fn call(&self, tool: &str, args: &J, client: &str) -> ToolResult {
        let s = self.settings();
        match tool {
            "list_connections" => {
                let list: Vec<J> = self
                    .engine
                    .list_connections()
                    .into_iter()
                    .filter_map(|c| {
                        let access = s.access.get(&c.id).copied().unwrap_or_default();
                        (access != Access::Off).then(|| {
                            json!({
                                "id": c.id,
                                "name": c.name,
                                "access": if access == Access::Write && c.read_only != Some(true) { "read-write (each write needs the user's approval)" } else { "read-only" },
                                "defaultDatabase": c.database,
                                "production": c.color == "red",
                            })
                        })
                    })
                    .collect();
                Ok(json!({ "connections": list, "note": "Call list_databases to see every database on a connection." }))
            }
            "list_databases" => {
                let (c, _) = self.connection(args, &s, Access::Read)?;
                Ok(json!({ "databases": self.engine.databases(&c.id).await? }))
            }
            "list_tables" => {
                let (c, _) = self.connection(args, &s, Access::Read)?;
                let db = self.database(args, &c)?;
                let objects = self.engine.objects(&c.id, &db).await?;
                let tables: Vec<J> = objects.tables.iter().map(|t| json!({ "name": t.name, "type": t.kind, "approxRows": t.rows })).collect();
                Ok(json!({ "database": db, "tables": tables }))
            }
            "describe_table" => {
                let (c, _) = self.connection(args, &s, Access::Read)?;
                let db = self.database(args, &c)?;
                let table = str_arg(args, "table")?;
                let columns = self.engine.columns(&c.id, &db, &table).await?;
                if columns.is_empty() {
                    return Err(ToolError(format!("Table `{db}`.`{table}` was not found.")));
                }
                let ddl = self.engine.query(&c.id, Some(&db), &format!("SHOW CREATE TABLE {}", qid(&table))).await?;
                let create = ddl.first().and_then(|r| r.rows.first()).and_then(|row| row.get(1)).and_then(J::as_str).map(str::to_string);
                let rel = self.engine.foreign_keys(&c.id, &db, &table).await.unwrap_or_default();
                let cols: Vec<J> = columns.iter().map(|c| json!({ "name": c.name, "type": c.col_type, "nullable": c.nullable, "primaryKey": c.pk, "default": c.default_value, "comment": c.comment })).collect();
                let referenced_by: Vec<J> = rel.incoming.iter().map(|f| json!({ "table": f.table, "columns": f.columns, "references": f.ref_columns })).collect();
                Ok(json!({ "database": db, "table": table, "columns": cols, "createStatement": create, "referencedBy": referenced_by }))
            }
            "query" => {
                let (c, _) = self.connection(args, &s, Access::Read)?;
                let db = self.database(args, &c).ok();
                let sql = str_arg(args, "sql")?;
                if let Some(problem) = read_only_problem(&sql) {
                    return Err(ToolError(problem));
                }
                self.run(client, "query", &c, db, vec![split_sql(&sql).remove(0).sql], true, &s).await
            }
            "execute" => {
                let c = self.writable(args, &s)?;
                let db = self.database(args, &c).ok();
                let sql = str_arg(args, "sql")?;
                let statements: Vec<String> = split_sql(&sql).into_iter().map(|s| s.sql).collect();
                if statements.is_empty() {
                    return Err(ToolError("No SQL statement given.".into()));
                }
                let request = Approval { id: uuid::Uuid::new_v4().to_string(), client: client.to_string(), conn_id: c.id.clone(), conn_name: c.name.clone(), db: db.clone(), statements: statements.clone(), note: None };
                if !self.host.approve(request).await {
                    let a = Activity { client: client.into(), tool: "execute".into(), conn_id: c.id.clone(), conn_name: c.name.clone(), db, sql: crate::history::join_statements(&statements), ok: false, error: Some("Rejected by the user".into()), ms: 0 };
                    self.host.activity(&a, &[]);
                    return Err(ToolError("The user rejected this change in MySQL Lens. Do not retry it unchanged; ask the user what to do instead.".into()));
                }
                self.run(client, "execute", &c, db, statements, false, &s).await
            }
            "export" => {
                let (c, _) = self.connection(args, &s, Access::Read)?;
                self.export(client, &c, args, &s).await
            }
            "import" => {
                let c = self.writable(args, &s)?;
                self.import(client, &c, args, &s).await
            }
            _ => Err(ToolError(format!("Unknown tool: {tool}"))),
        }
    }

    /// Streams a read query or a whole table into a new file in the export folder.
    async fn export(&self, client: &str, c: &Connection, args: &J, s: &McpSettings) -> ToolResult {
        let format_name = args.get("format").and_then(J::as_str).unwrap_or("csv").to_ascii_lowercase();
        let format = Format::parse(&format_name).map_err(|_| ToolError(format!("Unknown format `{format_name}`. Use csv, tsv, json, sql, markdown or xlsx.")))?;
        let table = args.get("table").and_then(J::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
        let sql_arg = args.get("sql").and_then(J::as_str).map(str::trim).filter(|q| !q.is_empty()).map(str::to_string);
        let (db, sql) = match (&sql_arg, &table) {
            (Some(q), _) => {
                if let Some(problem) = read_only_problem(q) {
                    return Err(ToolError(problem));
                }
                (self.database(args, c).ok(), split_sql(q).remove(0).sql)
            }
            (None, Some(t)) => {
                let db = self.database(args, c)?;
                let sql = format!("SELECT * FROM {}.{}", qid(&db), qid(t));
                (Some(db), sql)
            }
            (None, None) => return Err(ToolError("Pass `sql` (one read statement) or `table`.".into())),
        };
        let dir = self.export_dir(s);
        std::fs::create_dir_all(&dir).map_err(|e| ToolError(format!("Could not create the export folder {} ({e}).", dir.display())))?;
        let stem = args.get("fileName").and_then(J::as_str).map(safe_stem).filter(|n| !n.is_empty()).unwrap_or_else(|| safe_stem(table.as_deref().unwrap_or("export")));
        let path = free_path(&dir, &stem, extension(format));
        let sheet = table.clone().unwrap_or_else(|| stem.clone());

        let run_id = format!("mcp-{}", uuid::Uuid::new_v4().simple());
        let started = Instant::now();
        let timeout = Duration::from_secs(s.timeout_secs.clamp(1, 3600));
        let watchdog = self.watchdog(&run_id, timeout);
        let res = self.engine.export_ai(&c.id, db.as_deref(), &sql, format, &path, &sheet, &run_id).await;
        watchdog.abort();
        let timed_out = started.elapsed() >= timeout;
        let res = match res {
            Ok(_) if timed_out => {
                let _ = std::fs::remove_file(&path);
                Err(timeout_note(timeout))
            }
            Ok(rows) => Ok(rows),
            Err(_) if timed_out => Err(timeout_note(timeout)),
            Err(e) => Err(e.to_string()),
        };
        let a = Activity { client: client.into(), tool: "export".into(), conn_id: c.id.clone(), conn_name: c.name.clone(), db, sql, ok: res.is_ok(), error: res.as_ref().err().cloned(), ms: started.elapsed().as_millis() as u64 };
        self.host.activity(&a, &[]);
        let rows = res.map_err(ToolError)?;
        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Ok(json!({ "path": path.display().to_string(), "format": format_name, "rows": rows, "bytes": bytes }))
    }

    /// Loads a CSV/JSON/Excel file into a table, or runs a .sql file, after the user approves.
    async fn import(&self, client: &str, c: &Connection, args: &J, s: &McpSettings) -> ToolResult {
        let path = self.import_path(&str_arg(args, "file")?, s)?;
        let shown = path.display().to_string();
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let kind = import_kind(&path).ok_or_else(|| ToolError("Import reads .csv, .tsv, .txt, .json, .jsonl, .ndjson, .xlsx, .xlsm, .xls, .ods, .sql or .sql.gz files.".into()))?;
        let db = self.database(args, c).ok();
        let started = Instant::now();
        let (statements, note) = if kind == "sql" {
            let (first, more) = sql_file_head(&path).map_err(|e| ToolError(e.to_string()))?;
            let note = format!("Runs the SQL file {shown} ({}){}. It stops at the first error; statements that already ran are not rolled back.", human_size(size), if more { ", first statements shown" } else { "" });
            (first, note)
        } else {
            let db = db.clone().ok_or_else(|| ToolError("Pass `database` for a data import (see list_databases).".into()))?;
            let table = str_arg(args, "table")?;
            let (plan, options, rows) = self.import_plan(c, &db, &table, &path, args).await?;
            let mut statements = Vec::new();
            if plan.create_table {
                let defs = plan.new_columns.iter().map(|n| format!("  {} {}", qid(&n.name), n.col_type)).collect::<Vec<_>>().join(",\n");
                statements.push(format!("CREATE TABLE {}.{} (\n{defs}\n)", qid(&db), qid(&table)));
            }
            let verb = match plan.mode.as_str() {
                "replace" => "REPLACE",
                "ignore" => "INSERT IGNORE",
                _ => "INSERT",
            };
            let cols: Vec<String> = if plan.create_table { plan.new_columns.iter().map(|n| qid(&n.name)).collect() } else { plan.mapping.iter().filter(|m| m.source >= 0).map(|m| qid(&m.column)).collect() };
            statements.push(format!("{verb} INTO {}.{} ({}) VALUES …", qid(&db), qid(&table), cols.join(", ")));
            let count = rows.map(|n| format!("{n} rows")).unwrap_or_else(|| human_size(size));
            let note = format!("Imports {shown} ({count}) in one transaction: if any row fails, nothing is saved{}.", if plan.create_table { " and the new table is dropped" } else { "" });
            return self.approve_and_import(client, c, Some(db), statements, note, ImportJob::Data { path, options, plan }, started).await;
        };
        self.approve_and_import(client, c, db, statements, note, ImportJob::Sql { path }, started).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn approve_and_import(&self, client: &str, c: &Connection, db: Option<String>, statements: Vec<String>, note: String, job: ImportJob, started: Instant) -> ToolResult {
        let sql = format!("-- {note}\n{}", crate::history::join_statements(&statements));
        let request = Approval { id: uuid::Uuid::new_v4().to_string(), client: client.to_string(), conn_id: c.id.clone(), conn_name: c.name.clone(), db: db.clone(), statements, note: Some(note) };
        if !self.host.approve(request).await {
            let a = Activity { client: client.into(), tool: "import".into(), conn_id: c.id.clone(), conn_name: c.name.clone(), db, sql, ok: false, error: Some("Rejected by the user".into()), ms: 0 };
            self.host.activity(&a, &[]);
            return Err(ToolError("The user rejected this import in MySQL Lens. Do not retry it unchanged; ask the user what to do instead.".into()));
        }
        let res = match &job {
            ImportJob::Data { path, options, plan } => self.engine.import_data(&c.id, db.as_deref().unwrap_or_default(), path, options, plan, |_| true).await.map(|rows| json!({ "rowsImported": rows, "table": plan.table, "createdTable": plan.create_table })),
            ImportJob::Sql { path } => self.engine.import_sql(&c.id, db.as_deref(), path, false, |_, _, _| true).await.map(|r| json!({ "statementsRun": r.statements })),
        };
        let a = Activity { client: client.into(), tool: "import".into(), conn_id: c.id.clone(), conn_name: c.name.clone(), db, sql, ok: res.is_ok(), error: res.as_ref().err().map(|e| e.to_string()), ms: started.elapsed().as_millis() as u64 };
        self.host.activity(&a, &[]);
        Ok(res?)
    }

    /// The target table's columns matched to the file's by name, or a new table typed from the file.
    async fn import_plan(&self, c: &Connection, db: &str, table: &str, path: &std::path::Path, args: &J) -> std::result::Result<(ImportPlan, SourceOptions, Option<u64>), ToolError> {
        let mut options = data_import::detect(path)?;
        if let Some(h) = args.get("header").and_then(J::as_bool) {
            options.header = h;
        }
        if let Some(d) = args.get("delimiter").and_then(J::as_str).filter(|d| !d.is_empty()) {
            options.delimiter = d.to_string();
        }
        options.sheet = args.get("sheet").and_then(J::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let preview = data_import::preview(path, Some(options.clone()))?;
        if preview.source_columns.is_empty() {
            return Err(ToolError("The file has no columns to import.".into()));
        }
        let mode = args.get("mode").and_then(J::as_str).unwrap_or("insert").to_ascii_lowercase();
        if !matches!(mode.as_str(), "insert" | "ignore" | "replace") {
            return Err(ToolError(format!("Unknown mode `{mode}`. Use insert, ignore or replace.")));
        }
        let existing = self.engine.columns(&c.id, db, table).await?;
        let mut plan = ImportPlan { create_table: existing.is_empty(), table: table.to_string(), new_columns: vec![], mapping: vec![], mode, truncate_first: false, empty_as_null: true, batch_size: 500 };
        if plan.create_table {
            plan.new_columns = new_columns(&preview.source_columns, &preview.inferred_types);
        } else {
            plan.mapping = existing
                .iter()
                .map(|col| Mapping { column: col.name.clone(), source: preview.source_columns.iter().position(|s| s.trim().eq_ignore_ascii_case(&col.name)).map(|i| i as i64).unwrap_or(-1) })
                .collect();
            if plan.mapping.iter().all(|m| m.source < 0) {
                return Err(ToolError(format!(
                    "No file column matches a column of `{db}`.`{table}`. File columns: {}. Table columns: {}. Rename the file's header row or import into a new table.",
                    preview.source_columns.join(", "),
                    existing.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ")
                )));
            }
        }
        Ok((plan, preview.options, preview.row_count))
    }

    /// `file` as given when absolute, otherwise inside the export folder.
    fn import_path(&self, file: &str, s: &McpSettings) -> std::result::Result<PathBuf, ToolError> {
        let given = PathBuf::from(file.trim());
        let path = if given.is_absolute() { given } else { self.export_dir(s).join(given) };
        if !path.is_file() {
            return Err(ToolError(format!("File {} was not found. Pass an absolute path, or a file name inside the export folder {}.", path.display(), self.export_dir(s).display())));
        }
        Ok(path)
    }

    fn export_dir(&self, s: &McpSettings) -> PathBuf {
        if s.export_dir.trim().is_empty() {
            self.host.export_dir()
        } else {
            PathBuf::from(s.export_dir.trim())
        }
    }

    /// Cancels `run_id` once `timeout` has passed; abort the handle when the run ends.
    fn watchdog(&self, run_id: &str, timeout: Duration) -> tokio::task::JoinHandle<()> {
        let engine = self.engine.clone();
        let rid = run_id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let _ = engine.cancel(&rid).await;
        })
    }

    /// Runs statements with the timeout and row limit, reports the activity, and
    /// shapes the results for the AI.
    #[allow(clippy::too_many_arguments)]
    async fn run(&self, client: &str, tool: &str, c: &Connection, db: Option<String>, statements: Vec<String>, read_only: bool, s: &McpSettings) -> ToolResult {
        let run_id = format!("mcp-{}", uuid::Uuid::new_v4().simple());
        let started = Instant::now();
        let timeout = Duration::from_secs(s.timeout_secs.clamp(1, 3600));
        let watchdog = self.watchdog(&run_id, timeout);
        let res = self.engine.run_ai(&c.id, db.as_deref(), &statements, read_only, &run_id).await;
        watchdog.abort();
        let timed_out = started.elapsed() >= timeout;
        let sql = crate::history::join_statements(&statements);
        let mut results = match res {
            Ok(r) => r,
            Err(e) => {
                let a = Activity { client: client.into(), tool: tool.into(), conn_id: c.id.clone(), conn_name: c.name.clone(), db, sql, ok: false, error: Some(e.to_string()), ms: started.elapsed().as_millis() as u64 };
                self.host.activity(&a, &[]);
                return Err(ToolError(e.to_string()));
            }
        };
        // A killed statement may still report success (SLEEP returns 1), so the
        // timeout itself decides: partial results are never passed on as complete.
        if timed_out {
            let stop = timeout_note(timeout);
            match results.iter_mut().find(|r| r.kind == "error") {
                Some(r) => r.error = Some(stop),
                None => results.push(ResultSet { kind: "error".into(), sql: String::new(), columns: vec![], rows: vec![], total_rows: 0, affected_rows: None, error: Some(stop), ms: 0 }),
            }
        }
        let error = results.iter().find_map(|r| r.error.clone());
        let a = Activity { client: client.into(), tool: tool.into(), conn_id: c.id.clone(), conn_name: c.name.clone(), db, sql, ok: error.is_none(), error: error.clone(), ms: started.elapsed().as_millis() as u64 };
        self.host.activity(&a, &results);
        if let Some(e) = error {
            return Err(ToolError(e));
        }
        Ok(json!({ "results": results.iter().map(|r| shape(r, s.max_rows)).collect::<Vec<_>>() }))
    }

    /// The connection named in `args` (id or name), if AI may use it at least at `need`.
    fn connection(&self, args: &J, s: &McpSettings, need: Access) -> std::result::Result<(Connection, Access), ToolError> {
        let key = str_arg(args, "connection")?;
        let all = self.engine.list_connections();
        let c = all
            .iter()
            .find(|c| c.id == key)
            .or_else(|| all.iter().find(|c| c.name.eq_ignore_ascii_case(&key)))
            .cloned()
            .ok_or_else(|| ToolError(format!("No connection “{key}”. Call list_connections to see the available ones.")))?;
        let access = s.access.get(&c.id).copied().unwrap_or_default();
        if access == Access::Off || (need == Access::Write && access != Access::Write) {
            return Err(ToolError(format!("Connection “{}” is not enabled for AI. The user can enable it in MySQL Lens → AI access (MCP).", c.name)));
        }
        Ok((c, access))
    }

    /// The connection named in `args`, if the user let AI change data on it.
    fn writable(&self, args: &J, s: &McpSettings) -> std::result::Result<Connection, ToolError> {
        let (c, access) = self.connection(args, s, Access::Read)?;
        if access != Access::Write || c.read_only == Some(true) {
            return Err(ToolError(format!("Connection “{}” is read-only for AI. The user can allow writes in MySQL Lens → AI access (MCP).", c.name)));
        }
        Ok(c)
    }

    /// The `database` argument, or the connection's default database.
    fn database(&self, args: &J, c: &Connection) -> std::result::Result<String, ToolError> {
        args.get("database")
            .and_then(J::as_str)
            .filter(|d| !d.trim().is_empty())
            .map(str::to_string)
            .or_else(|| c.database.clone().filter(|d| !d.is_empty()))
            .ok_or_else(|| ToolError("This connection has no default database: pass `database` (see list_databases).".into()))
    }
}

enum ImportJob {
    Data { path: PathBuf, options: SourceOptions, plan: ImportPlan },
    Sql { path: PathBuf },
}

/// "sql" or "data" from the file name, None for files import cannot read.
fn import_kind(path: &std::path::Path) -> Option<&'static str> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".sql") || name.ends_with(".sql.gz") {
        return Some("sql");
    }
    let ext = name.rsplit_once('.')?.1;
    ["csv", "tsv", "txt", "json", "jsonl", "ndjson", "xlsx", "xlsm", "xls", "ods"].contains(&ext).then_some("data")
}

/// Up to 20 statements from the start of a .sql / .sql.gz file, and whether more follow.
fn sql_file_head(path: &std::path::Path) -> Result<(Vec<String>, bool)> {
    use std::io::Read;
    const HEAD: u64 = 256 * 1024;
    let file = std::fs::File::open(path)?;
    let gz = path.to_string_lossy().to_ascii_lowercase().ends_with(".gz");
    let reader: Box<dyn Read> = if gz { Box::new(flate2::read::GzDecoder::new(file)) } else { Box::new(file) };
    let mut bytes = Vec::new();
    reader.take(HEAD + 1).read_to_end(&mut bytes)?;
    let cut = bytes.len() as u64 > HEAD;
    bytes.truncate(HEAD as usize);
    let text = String::from_utf8_lossy(&bytes);
    let mut statements: Vec<String> = split_sql(text.trim_start_matches('\u{feff}')).into_iter().map(|s| s.sql).collect();
    if cut {
        statements.pop();
    }
    let more = cut || statements.len() > 20;
    statements.truncate(20);
    if statements.is_empty() {
        return Err(msg("The file holds no SQL statements."));
    }
    Ok((statements, more))
}

/// Columns for a new table: the file's header names, made unique, typed from the data.
fn new_columns(sources: &[String], types: &[String]) -> Vec<NewColumn> {
    let mut seen = std::collections::HashSet::new();
    sources
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            let base: String = raw.trim().chars().take(60).collect();
            let base = if base.is_empty() { format!("column_{}", i + 1) } else { base };
            let mut name = base.clone();
            let mut n = 2;
            while !seen.insert(name.to_ascii_lowercase()) {
                name = format!("{base}_{n}");
                n += 1;
            }
            NewColumn { name, col_type: types.get(i).cloned().unwrap_or_else(|| "TEXT".into()), source: i }
        })
        .collect()
}

fn human_size(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.0} KB", b as f64 / (1 << 10) as f64),
        b => format!("{b} bytes"),
    }
}

fn timeout_note(timeout: Duration) -> String {
    format!("Stopped after the {}-second limit set in MySQL Lens. Make the query cheaper (filters, LIMIT, indexes) or ask the user to raise the limit.", timeout.as_secs())
}

fn extension(f: Format) -> &'static str {
    match f {
        Format::Csv => "csv",
        Format::Tsv => "tsv",
        Format::Json => "json",
        Format::Sql => "sql",
        Format::Markdown => "md",
        Format::Xlsx => "xlsx",
    }
}

/// A file name without folders, extension or characters Windows rejects.
fn safe_stem(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let base = match base.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && (Format::parse(&ext.to_ascii_lowercase()).is_ok() || ext.eq_ignore_ascii_case("md")) => stem,
        _ => base,
    };
    let clean: String = base.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).take(100).collect();
    let clean = clean.trim_matches(|c: char| c == '.' || c.is_whitespace()).to_string();
    let reserved = ["con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9"];
    if reserved.contains(&clean.split('.').next().unwrap_or("").trim_end().to_ascii_lowercase().as_str()) {
        format!("_{clean}")
    } else {
        clean
    }
}

/// `dir/stem.ext`, or `dir/stem (2).ext` … when that file exists, so nothing is overwritten.
fn free_path(dir: &std::path::Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    (2..).map(|n| dir.join(format!("{stem} ({n}).{ext}"))).find(|p| !p.exists()).unwrap_or(first)
}

fn str_arg(args: &J, name: &str) -> std::result::Result<String, ToolError> {
    args.get(name).and_then(J::as_str).map(str::to_string).filter(|v| !v.trim().is_empty()).ok_or_else(|| ToolError(format!("Missing argument `{name}`.")))
}

/// One result set as JSON for the AI, with the row limit and long cells cut.
fn shape(r: &ResultSet, max_rows: usize) -> J {
    match r.kind.as_str() {
        "rows" => {
            let rows: Vec<Vec<J>> = r.rows.iter().take(max_rows).map(|row| row.iter().map(cut_cell).collect()).collect();
            let shown = rows.len() as u64;
            json!({
                "columns": r.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
                "rows": rows,
                "rowCount": r.total_rows,
                "truncated": r.total_rows > shown,
                "note": if r.total_rows > shown { Some(format!("Only the first {shown} of {} rows are included (limit set in MySQL Lens). Narrow the query or use LIMIT/aggregates.", r.total_rows)) } else { None },
            })
        }
        _ => json!({ "statement": r.sql, "affectedRows": r.affected_rows.unwrap_or(0) }),
    }
}

fn cut_cell(v: &J) -> J {
    match v {
        J::String(s) if s.chars().count() > MAX_CELL_CHARS => {
            let cut: String = s.chars().take(MAX_CELL_CHARS).collect();
            J::String(format!("{cut}… ({} characters in total)", s.chars().count()))
        }
        other => other.clone(),
    }
}

/// Text content for clients that do not read structured content.
fn text_of(v: &J) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn tools() -> J {
    let conn = json!({ "type": "string", "description": "Connection id or name from list_connections." });
    let db = json!({ "type": "string", "description": "Database (schema). Defaults to the connection's default database." });
    json!([
        {
            "name": "list_connections",
            "title": "List connections",
            "description": "MySQL/MariaDB connections the user enabled for AI in MySQL Lens, with their access level.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "list_databases",
            "title": "List databases",
            "description": "Databases (schemas) on a connection, without the system schemas.",
            "inputSchema": { "type": "object", "properties": { "connection": conn }, "required": ["connection"] },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "list_tables",
            "title": "List tables",
            "description": "Tables and views of a database with approximate row counts.",
            "inputSchema": { "type": "object", "properties": { "connection": conn, "database": db }, "required": ["connection"] },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "describe_table",
            "title": "Describe table",
            "description": "Columns, CREATE TABLE statement (indexes, foreign keys) and the tables that reference this one.",
            "inputSchema": { "type": "object", "properties": { "connection": conn, "database": db, "table": { "type": "string" } }, "required": ["connection", "table"] },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "query",
            "title": "Run a read query",
            "description": "Runs one read statement (SELECT, SHOW, DESCRIBE, EXPLAIN, WITH … SELECT) in a read-only transaction. Results are limited to the row limit set by the user.",
            "inputSchema": { "type": "object", "properties": { "connection": conn, "database": db, "sql": { "type": "string" } }, "required": ["connection", "sql"] },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "execute",
            "title": "Change data or schema",
            "description": "Runs INSERT/UPDATE/DELETE/DDL statements. Only on connections the user made read-write for AI; the user sees the SQL in MySQL Lens and must approve it before it runs.",
            "inputSchema": { "type": "object", "properties": { "connection": conn, "database": db, "sql": { "type": "string", "description": "One or more statements separated by ;" } }, "required": ["connection", "sql"] },
            "annotations": { "readOnlyHint": false, "destructiveHint": true }
        },
        {
            "name": "export",
            "title": "Export to a file",
            "description": "Saves the full result of one read statement, or a whole table, to a new file on the user's computer (no row limit). The file goes to the export folder set in MySQL Lens and never overwrites an existing file; the result gives its path.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": conn,
                    "database": db,
                    "sql": { "type": "string", "description": "One read statement (SELECT, SHOW, WITH … SELECT). Omit to export `table`." },
                    "table": { "type": "string", "description": "Table to export whole when `sql` is omitted; also names the Excel sheet." },
                    "format": { "type": "string", "enum": ["csv", "tsv", "json", "sql", "markdown", "xlsx"], "default": "csv" },
                    "fileName": { "type": "string", "description": "File name without folder; the extension is added. Defaults to the table name or \"export\"." }
                },
                "required": ["connection"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false }
        },
        {
            "name": "import",
            "title": "Import a file",
            "description": "Loads a CSV/TSV, JSON/JSONL or Excel file into a table, or runs a .sql / .sql.gz file. Only on connections the user made read-write for AI; the user sees what will happen in MySQL Lens and must approve it. A data file is matched to the table's columns by header name; when the table does not exist it is created with types guessed from the data. A data import is one transaction (all rows or none); a .sql file stops at the first error and keeps what already ran.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": conn,
                    "database": db,
                    "file": { "type": "string", "description": "Absolute path of the file, or a file name inside the export folder (where `export` writes)." },
                    "table": { "type": "string", "description": "Target table for CSV, JSON or Excel files. Not used for .sql files." },
                    "mode": { "type": "string", "enum": ["insert", "ignore", "replace"], "default": "insert", "description": "ignore skips rows whose key already exists; replace overwrites them." },
                    "header": { "type": "boolean", "description": "CSV only: whether the first row holds column names. Detected when omitted." },
                    "delimiter": { "type": "string", "description": "CSV only: , ; | or a tab. Detected when omitted." },
                    "sheet": { "type": "string", "description": "Excel only: sheet name. Defaults to the first sheet." }
                },
                "required": ["connection", "file"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false }
        }
    ])
}

/* ----------------------------- HTTP ----------------------------- */

/// A running server; dropping it (or `stop`) closes the port.
pub struct McpHandle {
    pub port: u16,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl McpHandle {
    pub fn stop(mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for McpHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
}

/// Starts listening on 127.0.0.1:`port` (0 picks a free port).
pub async fn serve(server: Arc<McpServer>, port: u16) -> Result<McpHandle> {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .map_err(|e| msg(format!("Could not open port {port} for the MCP server ({e}). Choose another port.")))?;
    let port = listener.local_addr()?.port();
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let server = server.clone();
                    tokio::spawn(async move {
                        let io = hyper_util::rt::TokioIo::new(stream);
                        let svc = hyper::service::service_fn(move |req| {
                            let server = server.clone();
                            async move { Ok::<_, std::convert::Infallible>(respond(&server, req, port).await) }
                        });
                        let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).await;
                    });
                }
            }
        }
    });
    Ok(McpHandle { port, stop: Some(tx) })
}

fn plain(status: StatusCode, text: &str) -> Response<Full<Bytes>> {
    Response::builder().status(status).header("content-type", "text/plain; charset=utf-8").body(Full::new(Bytes::from(text.to_string()))).unwrap()
}

/// Only local pages may call (blocks DNS-rebinding attacks from web sites).
fn local_origin(origin: &str) -> bool {
    ["http://localhost", "http://127.0.0.1", "https://localhost", "https://127.0.0.1"].iter().any(|o| origin == *o || origin.starts_with(&format!("{o}:")))
}

pub(crate) fn local_host(host: &str, port: u16) -> bool {
    [format!("127.0.0.1:{port}"), format!("localhost:{port}"), "127.0.0.1".into(), "localhost".into()].contains(&host.to_ascii_lowercase())
}

/// Compares in constant time, so the token cannot be guessed from response times.
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) async fn respond(server: &McpServer, req: Request<Incoming>, port: u16) -> Response<Full<Bytes>> {
    let header = |name: &str| req.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    if req.uri().path() != "/mcp" {
        return plain(StatusCode::NOT_FOUND, "MySQL Lens MCP server: use the /mcp endpoint.");
    }
    if !header("host").map(|h| local_host(&h, port)).unwrap_or(false) {
        return plain(StatusCode::FORBIDDEN, "Only local requests are accepted.");
    }
    if let Some(origin) = header("origin") {
        if !local_origin(&origin) {
            return plain(StatusCode::FORBIDDEN, "Requests from web pages are not accepted.");
        }
    }
    let token = server.settings().token;
    let auth = header("authorization").unwrap_or_default();
    if !auth.strip_prefix("Bearer ").map(|t| same(t.trim(), &token)).unwrap_or(false) {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("www-authenticate", "Bearer")
            .body(Full::new(Bytes::from_static(b"Missing or wrong token. Copy the configuration from MySQL Lens -> AI access (MCP).")))
            .unwrap();
    }
    let session = header("mcp-session-id");
    match *req.method() {
        Method::DELETE => {
            if let Some(s) = &session {
                server.end_session(s);
            }
            plain(StatusCode::OK, "")
        }
        Method::POST => {
            let body = match Limited::new(req.into_body(), MAX_BODY).collect().await {
                Ok(b) => b.to_bytes(),
                Err(_) => return plain(StatusCode::PAYLOAD_TOO_LARGE, "Request too large."),
            };
            let Ok(message) = serde_json::from_slice::<J>(&body) else {
                return json_response(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } }), None);
            };
            let (reply, new_session) = if let J::Array(batch) = &message {
                let mut out = Vec::new();
                for m in batch {
                    if let (Some(r), _) = server.handle(m, session.as_deref()).await {
                        out.push(r);
                    }
                }
                ((!out.is_empty()).then_some(J::Array(out)), None)
            } else {
                server.handle(&message, session.as_deref()).await
            };
            match reply {
                Some(r) => json_response(r, new_session),
                None => Response::builder().status(StatusCode::ACCEPTED).body(Full::new(Bytes::new())).unwrap(),
            }
        }
        // No server-initiated stream: clients fall back to plain request/response.
        _ => Response::builder().status(StatusCode::METHOD_NOT_ALLOWED).header("allow", "POST, DELETE").body(Full::new(Bytes::new())).unwrap(),
    }
}

fn json_response(v: J, session: Option<String>) -> Response<Full<Bytes>> {
    let mut b = Response::builder().status(StatusCode::OK).header("content-type", "application/json");
    if let Some(s) = session {
        b = b.header("mcp-session-id", s);
    }
    b.body(Full::new(Bytes::from(serde_json::to_vec(&v).unwrap_or_default()))).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_check() {
        for ok in ["SELECT 1", "  select * from t where a = 'x; y'", "-- note\nSHOW TABLES", "/* c */ explain select 1", "WITH x AS (SELECT 1) SELECT * FROM x", "desc t", "select 'into outfile' as s"] {
            assert_eq!(read_only_problem(ok), None, "{ok}");
        }
        for bad in ["UPDATE t SET a = 1", "select 1; select 2", "DROP TABLE t", "select * from t for update", "select * from t into  outfile '/tmp/x'", "", "/* select */ delete from t", "# select\ninsert into t values (1)"] {
            assert!(read_only_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn strips_comments_but_not_strings() {
        assert_eq!(strip_comments("a -- x\nb # y\nc /* z */ d 'e -- f'").split_whitespace().collect::<Vec<_>>(), ["a", "b", "c", "d", "'e", "--", "f'"]);
    }

    #[test]
    fn host_and_origin_checks() {
        assert!(local_host("127.0.0.1:7421", 7421));
        assert!(local_host("LOCALHOST:7421", 7421));
        assert!(!local_host("evil.com:7421", 7421));
        assert!(!local_host("127.0.0.1:80", 7421));
        assert!(local_origin("http://localhost:3000"));
        assert!(!local_origin("http://localhost.evil.com"));
        assert!(!local_origin("https://example.com"));
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "ab"));
    }

    #[test]
    fn settings_defaults_and_roundtrip() {
        let path = std::env::temp_dir().join(format!("lens-mcp-{}.json", uuid::Uuid::new_v4()));
        let store = McpSettingsStore::new(path.clone());
        let s = store.load();
        assert!(!s.enabled);
        assert_eq!(s.token.len(), 64);
        let mut s2 = s.clone();
        s2.access.insert("c1".into(), Access::Write);
        store.save(&s2).unwrap();
        assert_eq!(store.load(), s2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn export_file_names_are_safe() {
        assert_eq!(safe_stem("orders"), "orders");
        assert_eq!(safe_stem("../../etc/passwd"), "passwd");
        assert_eq!(safe_stem("C:\\Windows\\report.csv"), "report");
        assert_eq!(safe_stem("sales.xlsx"), "sales");
        assert_eq!(safe_stem("notes.md"), "notes");
        assert_eq!(safe_stem("v1.2"), "v1.2");
        assert_eq!(safe_stem("a:b*c?"), "a_b_c_");
        assert_eq!(safe_stem("CON"), "_CON");
        assert_eq!(safe_stem("nul.backup"), "_nul.backup");
        assert_eq!(safe_stem(" .. "), "");
    }

    #[test]
    fn import_kinds_and_columns() {
        use std::path::Path;
        assert_eq!(import_kind(Path::new("/x/dump.SQL")), Some("sql"));
        assert_eq!(import_kind(Path::new("/x/dump.sql.gz")), Some("sql"));
        assert_eq!(import_kind(Path::new("/x/a.csv")), Some("data"));
        assert_eq!(import_kind(Path::new("/x/a.xlsx")), Some("data"));
        assert_eq!(import_kind(Path::new("/x/id_rsa")), None);
        assert_eq!(import_kind(Path::new("/x/a.exe")), None);
        let cols = new_columns(&["id".into(), "".into(), "ID".into(), " name ".into()], &["INT".into(), "TEXT".into(), "INT".into()]);
        let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "column_2", "ID_2", "name"]);
        assert_eq!(cols[3].col_type, "TEXT");
        assert_eq!(cols[2].source, 2);
    }

    #[test]
    fn sql_file_head_shows_first_statements() {
        let dir = std::env::temp_dir().join(format!("lens-mcp-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let small = dir.join("a.sql");
        std::fs::write(&small, "\u{feff}CREATE TABLE t (a INT);\nINSERT INTO t VALUES (1);").unwrap();
        let (st, more) = sql_file_head(&small).unwrap();
        assert_eq!(st.len(), 2);
        assert!(!more);
        let big = dir.join("b.sql");
        std::fs::write(&big, "INSERT INTO t VALUES (1);\n".repeat(30)).unwrap();
        let (st, more) = sql_file_head(&big).unwrap();
        assert_eq!(st.len(), 20);
        assert!(more);
        let empty = dir.join("c.sql");
        std::fs::write(&empty, "-- nothing\n").unwrap();
        assert!(sql_file_head(&empty).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn export_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("lens-mcp-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_path(&dir, "t", "csv"), dir.join("t.csv"));
        std::fs::write(dir.join("t.csv"), "x").unwrap();
        assert_eq!(free_path(&dir, "t", "csv"), dir.join("t (2).csv"));
        std::fs::write(dir.join("t (2).csv"), "x").unwrap();
        assert_eq!(free_path(&dir, "t", "csv"), dir.join("t (3).csv"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rows_are_limited_and_cells_cut() {
        let r = ResultSet { kind: "rows".into(), sql: "select".into(), columns: vec![], rows: (0..5).map(|i| vec![J::from(i)]).collect(), total_rows: 5, affected_rows: None, error: None, ms: 0 };
        let v = shape(&r, 2);
        assert_eq!(v["rows"].as_array().unwrap().len(), 2);
        assert_eq!(v["truncated"], true);
        let long = J::String("x".repeat(MAX_CELL_CHARS + 10));
        assert!(cut_cell(&long).as_str().unwrap().ends_with(&format!("({} characters in total)", MAX_CELL_CHARS + 10)));
    }
}
