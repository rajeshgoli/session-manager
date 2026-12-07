use super::*;
use rusqlite::{params, types::ValueRef, Connection, OptionalExtension};
use std::{collections::HashMap, fs, path::PathBuf, time::Duration};

/// How long an ordinary connection waits for another artifacts.db writer.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct ArtifactStore {
    pub path: PathBuf,
    busy_timeout: Duration,
}
impl ArtifactStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            busy_timeout: BUSY_TIMEOUT,
        }
    }
    /// The same store, whose connections give up on a held writer after `timeout`.
    pub fn with_busy_timeout(mut self, timeout: Duration) -> Self {
        self.busy_timeout = timeout;
        self
    }
    pub fn open(&self) -> Result<Connection> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&self.path)?;
        conn.busy_timeout(self.busy_timeout)?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        conn.execute_batch(include_str!("schema.sql"))?;
        if !query(&conn, "PRAGMA table_info(artifact_completions)", &[])?
            .iter()
            .any(|c| c["name"] == "placement")
        {
            conn.execute(
                "ALTER TABLE artifact_completions ADD COLUMN placement TEXT",
                [],
            )?;
        }
        if !query(&conn, "PRAGMA table_info(backup_runs)", &[])?
            .iter()
            .any(|c| c["name"] == "update_json")
        {
            conn.execute("ALTER TABLE backup_runs ADD COLUMN update_json TEXT", [])?;
        }
        Ok(conn)
    }
    pub fn list(&self, root: &str) -> Result<Vec<Value>> {
        query(
            &self.open()?,
            "SELECT * FROM artifacts WHERE root=?1 ORDER BY name COLLATE NOCASE",
            &[&root],
        )
    }
    pub fn detail(&self, root: &str, name: &str) -> Result<Value> {
        detail(&self.open()?, root, name)
    }
}

/// Read each root table once on the request connection. Temporary copies retain
/// the source collations for the remaining cross-artifact detail checks; the
/// ordered child rows are grouped in memory for the list.
pub fn list_details_batched(
    conn: &Connection,
    root: &str,
    state: Option<&str>,
    epic: Option<&str>,
    since: &str,
) -> Result<(Vec<Value>, Vec<Value>)> {
    conn.execute_batch("PRAGMA temp_store=MEMORY")?;
    const TABLES: &[&str] = &[
        "artifacts",
        "artifact_consumers",
        "artifact_signals",
        "artifact_jobs",
        "artifact_inputs",
        "artifact_aliases",
        "artifact_events",
        "artifact_operations",
        "artifact_meta",
    ];
    // A connection serves all configured roots. Drop the previous root's copy
    // before installing the next one, including after an earlier failed call.
    for table in TABLES {
        conn.execute_batch(&format!("DROP TABLE IF EXISTS temp.{table}"))?;
    }
    for table in TABLES {
        let ddl: String = conn.query_row(
            "SELECT sql FROM main.sqlite_master WHERE type='table' AND name=?1",
            [table],
            |row| row.get(0),
        )?;
        let ddl = ddl.replacen("CREATE TABLE", "CREATE TEMP TABLE", 1);
        conn.execute_batch(&ddl)?;
        if matches!(*table, "artifact_operations" | "artifact_meta") {
            // The `ahead` field considers operations in every root.
            conn.execute_batch(&format!(
                "INSERT INTO temp.{table} SELECT * FROM main.{table}"
            ))?;
        } else {
            conn.execute(
                &format!("INSERT INTO temp.{table} SELECT * FROM main.{table} WHERE root=?1"),
                [root],
            )?;
        }
    }
    conn.execute_batch(
        "CREATE INDEX temp.batch_events_name ON artifact_events(root,name COLLATE NOCASE,id DESC);
         CREATE INDEX temp.batch_signals_name ON artifact_signals(root,name);
         CREATE INDEX temp.batch_aliases_target ON artifact_aliases(root,target_name);
         CREATE INDEX temp.batch_operations_set ON artifact_operations(root,set_id,id DESC);",
    )?;
    let result = (|| {
        let recent = query(conn, "SELECT kind,COUNT(*) count FROM artifact_events WHERE root=?1 AND kind IN ('frozen','thawed','deleted','moved') AND at>=?2 GROUP BY kind", &[&root,&since])?;
        let mut children: HashMap<&str, HashMap<String, Vec<Value>>> = HashMap::new();
        for (field, sql, name_field) in [
            ("consumers", "SELECT *, repo || '#' || number AS ref, COALESCE(last_state,'UNKNOWN') AS state FROM artifact_consumers WHERE root=?1 ORDER BY name COLLATE NOCASE,repo,number", "name"),
            ("signals", "SELECT * FROM artifact_signals WHERE root=?1 ORDER BY rowid", "name"),
            ("jobs", "SELECT * FROM artifact_jobs WHERE root=?1 ORDER BY name COLLATE NOCASE,seq", "name"),
            ("inputs", "SELECT * FROM artifact_inputs WHERE root=?1 ORDER BY name COLLATE NOCASE,input COLLATE NOCASE,job_id", "name"),
            ("aliases", "SELECT * FROM artifact_aliases WHERE root=?1 ORDER BY alias COLLATE NOCASE", "target_name"),
        ] {
            let mut groups: HashMap<String, Vec<Value>> = HashMap::new();
            for row in query(conn, sql, &[&root])? {
                let key = row[name_field].as_str().unwrap_or_default().to_ascii_lowercase();
                groups.entry(key).or_default().push(row);
            }
            children.insert(field, groups);
        }
        let mut events: HashMap<String, Vec<Value>> = HashMap::new();
        let mut reports: HashMap<String, Value> = HashMap::new();
        for row in query(
            conn,
            "SELECT * FROM artifact_events WHERE root=?1 ORDER BY id DESC",
            &[&root],
        )? {
            let key = row["name"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if row["kind"] == "report" && !reports.contains_key(&key) {
                reports.insert(
                    key.clone(),
                    json!({"actor":row["actor"],"at":row["at"],"detail_json":row["detail_json"]}),
                );
            }
            let group = events.entry(key).or_default();
            if group.len() < 50 {
                group.push(row);
            }
        }
        let mut operations = HashMap::new();
        for mut row in query(conn, "SELECT id,kind,phase,created_at,finished_at,error,set_id FROM artifact_operations WHERE root=?1 ORDER BY id DESC", &[&root])? {
            let set_id = row["set_id"].as_str().unwrap_or_default().to_owned();
            row.as_object_mut().unwrap().remove("set_id");
            operations.entry(set_id).or_insert(row);
        }
        let rate = thaw_rate(conn, root)?;
        let cold_days = meta(conn, &format!("cold_days:{root}"))?
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(14);
        let mut details = Vec::new();
        for mut artifact in query(
            conn,
            "SELECT * FROM artifacts WHERE root=?1 ORDER BY name COLLATE NOCASE",
            &[&root],
        )? {
            if state.is_some_and(|s| artifact["state"] != s)
                || epic.is_some_and(|e| artifact["epic"] != e)
            {
                continue;
            }
            let name = artifact["name"].as_str().unwrap().to_owned();
            let key = name.to_ascii_lowercase();
            for field in ["consumers", "signals", "jobs", "inputs", "aliases"] {
                artifact[field] = json!(children
                    .get_mut(field)
                    .unwrap()
                    .remove(&key)
                    .unwrap_or_default());
            }
            artifact["events"] = json!(events.remove(&key).unwrap_or_default());
            let set_id = artifact["set_id"].as_str().unwrap_or(&name);
            artifact["operation"] = operations.get(set_id).cloned().unwrap_or(Value::Null);
            operation_ahead(conn, &mut artifact)?;
            details.push(finish_detail(
                conn,
                root,
                &name,
                artifact,
                Some(rate),
                Some(cold_days),
                Some(reports.remove(&key).unwrap_or(Value::Null)),
            )?);
        }
        Ok((details, recent))
    })();
    for table in TABLES {
        conn.execute_batch(&format!("DROP TABLE IF EXISTS temp.{table}"))?;
    }
    result
}
/// Whether `error` is SQLite reporting another connection's lock.
pub fn is_busy(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(code, _))
                if matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    })
}
pub fn query(conn: &Connection, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<_> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let rows = stmt
        .query_map(args, |row| {
            let mut obj = serde_json::Map::new();
            for (i, name) in names.iter().enumerate() {
                let value = match row.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => json!(n),
                    ValueRef::Real(n) => json!(n),
                    ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                    ValueRef::Blob(_) => Value::Null,
                };
                obj.insert(name.clone(), value);
            }
            Ok(Value::Object(obj))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}
pub fn artifact(conn: &Connection, root: &str, name: &str) -> Result<Value> {
    query(
        conn,
        "SELECT * FROM artifacts WHERE root=?1 AND name=?2",
        &[&root, &name],
    )?
    .pop()
    .ok_or_else(|| anyhow::anyhow!("artifact not found: {name}"))
}
pub fn detail(conn: &Connection, root: &str, name: &str) -> Result<Value> {
    let mut value = artifact(conn, root, name)?;
    for (key,sql) in [
        ("consumers","SELECT *, repo || '#' || number AS ref, COALESCE(last_state,'UNKNOWN') AS state FROM artifact_consumers WHERE root=?1 AND name=?2"),
        ("signals","SELECT * FROM artifact_signals WHERE root=?1 AND name=?2"),
        ("jobs","SELECT * FROM artifact_jobs WHERE root=?1 AND name=?2 ORDER BY seq"),
        ("inputs","SELECT * FROM artifact_inputs WHERE root=?1 AND name=?2"),
        ("aliases","SELECT * FROM artifact_aliases WHERE root=?1 AND target_name=?2"),
        ("events","SELECT * FROM artifact_events WHERE root=?1 AND name=?2 COLLATE NOCASE ORDER BY id DESC LIMIT 50"),
    ] {value[key]=json!(query(conn,sql,&[&root,&name])?);}
    value["operation"] = query(conn, "SELECT id,kind,phase,created_at,finished_at,error FROM artifact_operations WHERE root=?1 AND set_id=?2 ORDER BY id DESC LIMIT 1", &[&root, &value["set_id"].as_str().unwrap_or(name)])?.pop().unwrap_or(Value::Null);
    operation_ahead(conn, &mut value)?;
    finish_detail(conn, root, name, value, None, None, None)
}
fn operation_ahead(conn: &Connection, value: &mut Value) -> Result<()> {
    // Operations run one at a time across every root, oldest first.
    if let Some(id) = value["operation"]["id"].as_i64().filter(|_| {
        !matches!(
            value["operation"]["phase"].as_str(),
            Some("done" | "failed")
        )
    }) {
        value["operation"]["ahead"] = json!(query(
            conn,
            "SELECT id,kind,phase,json_extract(members_json,'$[0].name') AS name FROM artifact_operations WHERE phase NOT IN ('done','failed') AND id<?1 ORDER BY id",
            &[&id]
        )?);
    }
    Ok(())
}
fn finish_detail(
    conn: &Connection,
    root: &str,
    name: &str,
    mut value: Value,
    rate: Option<f64>,
    cold_days: Option<i64>,
    report: Option<Value>,
) -> Result<Value> {
    value["thaw_eta_seconds"] = json!(
        value["data_bytes"].as_u64().unwrap_or(0) as f64
            / rate.map_or_else(|| thaw_rate(conn, root), Ok)?
    );
    let jobs = value["jobs"].as_array().unwrap();
    value["rebuild_seconds"] = json!(jobs
        .iter()
        .filter(|j| j["state"] == "succeeded")
        .map(|j| j["wall_seconds"].as_f64().unwrap_or(0.0))
        .sum::<f64>());
    let missing_input: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM artifact_inputs i LEFT JOIN artifacts a ON a.root=i.root AND a.name=i.input WHERE i.root=?1 AND i.name=?2 AND (a.name IS NULL OR a.state='deleted'))", rusqlite::params![root,name], |r| r.get(0))?;
    value["rebuildable"] =
        json!(value["recipe_complete"] == 1 && !has_gpu(&value) && !missing_input);
    value["dependents"] = json!(query(conn, "SELECT DISTINCT i.name FROM artifact_inputs i JOIN artifacts a ON a.root=i.root AND a.name=i.name WHERE i.root=?1 AND i.input IN (SELECT name FROM artifacts WHERE root=?1 AND set_id=?2) AND a.state!='deleted' AND a.set_id<>?2", &[&root, &value["set_id"].as_str().unwrap_or(name)])?);
    value["hot"] = json!(super::hotcold::is_hot(
        conn,
        root,
        name,
        match cold_days {
            Some(days) => days,
            None => meta(conn, &format!("cold_days:{root}"))?
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(14),
        },
        OffsetDateTime::now_utc()
    )?);
    value["consumer_unverifiable"] = json!(value["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["state"] == "UNKNOWN" && c["checked_at"].is_string()));
    value["backup_due"] =
        json!(value["backup_stamp"] != value["content_stamp"] || value["backed_up_at"].is_null());
    let needs = super::needs_you::item(conn, &value)?;
    value["needs_owner"] = json!(needs.is_some());
    value["needs_you"] = needs.unwrap_or(Value::Null);
    value["investigating"] = json!(meta(
        conn,
        &format!("investigating:{root}:{}", name.to_ascii_lowercase())
    )?
    .filter(|s| !s.is_empty()));
    value["size_error"] = json!(meta(conn, &format!("size_error:{root}:{name}"))?);
    value["report"] = match report {
        Some(report) => report,
        None => query(conn, "SELECT actor,at,detail_json FROM artifact_events WHERE root=?1 AND name=?2 COLLATE NOCASE AND kind='report' ORDER BY id DESC LIMIT 1", &[&root,&name])?.pop().unwrap_or(Value::Null),
    };
    Ok(value)
}
pub fn thaw_rate(conn: &Connection, root: &str) -> Result<f64> {
    let samples = query(conn,"SELECT detail_json FROM artifact_events WHERE root=?1 AND kind='thaw_measured' ORDER BY id DESC LIMIT 5",&[&root])?;
    let mut rates = Vec::new();
    for sample in samples {
        let v: Value = serde_json::from_str(sample["detail_json"].as_str().unwrap_or("{}"))?;
        let seconds = v["seconds"].as_f64().unwrap_or(0.0);
        let bytes = v["data_bytes"].as_f64().unwrap_or(0.0);
        if seconds > 0.0 && bytes > 0.0 {
            rates.push(bytes / seconds);
        }
    }
    if rates.len() < 5 {
        return Ok(100_000_000_000.0 / 60.0);
    }
    rates.sort_by(f64::total_cmp);
    Ok(rates[2])
}

pub fn has_gpu(a: &Value) -> bool {
    a["gpu_hours"].as_f64().unwrap_or(0.0) > 0.0 || a["gpu_cost_usd"].as_f64().unwrap_or(0.0) > 0.0
}
pub fn event(
    conn: &Connection,
    root: &str,
    name: &str,
    kind: &str,
    actor: &str,
    detail: Value,
) -> Result<()> {
    conn.execute("INSERT INTO artifact_events(root,name,at,kind,actor,detail_json) VALUES(?1,?2,?3,?4,?5,?6)",params![root,name,now(),kind,actor,detail.to_string()])?;
    Ok(())
}
pub fn meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM artifact_meta WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}
pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute("INSERT INTO artifact_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![key,value])?;
    Ok(())
}
