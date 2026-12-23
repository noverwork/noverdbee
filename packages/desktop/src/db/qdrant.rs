//! Qdrant, over its REST API. Collections stand in for tables, points for
//! rows, and the editor runs requests: a method and a path, with a JSON body
//! on the lines below.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE};
use reqwest::{Client, Method, Url};
use serde_json::{json, Value as Json};
use shared::DbConnectionRecord;
use tokio::sync::Notify;

use super::tunnel::{self, Tunnel};
use super::{
    Column, ColumnInfo, ObjectKind, Outcome, ResultSet, StatementResult, TableInfo, TableRef,
    Value, ROW_LIMIT,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a request the app makes may take. Requests from the editor may
/// take as long as the user lets them.
const BROWSE_TIMEOUT: Duration = Duration::from_secs(30);

/// `POST /collections/{name}/points/...` requests that only read; the empty
/// one fetches points by id.
const READS: &[&str] = &[
    "",
    "count",
    "discover",
    "discover/batch",
    "query",
    "query/batch",
    "query/groups",
    "recommend",
    "recommend/batch",
    "recommend/groups",
    "scroll",
    "search",
    "search/batch",
    "search/groups",
    "search/matrix/offsets",
    "search/matrix/pairs",
];

pub struct QdrantSession {
    client: Client,
    /// `https://host:port`
    base: String,
    read_only: bool,
    /// By collection and filter: the point that follows the first N rows.
    /// Qdrant pages by point id, the grid by row count.
    offsets: Mutex<HashMap<(String, String), HashMap<usize, Json>>>,
    cancel: Notify,
    closed: AtomicBool,
    /// The forward every request goes through; closes with the session.
    tunnel: Option<Tunnel>,
}

impl fmt::Debug for QdrantSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("QdrantSession")
            .finish_non_exhaustive()
    }
}

impl QdrantSession {
    pub async fn open(record: &DbConnectionRecord) -> Result<Self, String> {
        let tunnel = tunnel::open(record).await?;
        let port = match &tunnel {
            Some(tunnel) => tunnel.port,
            None => {
                u16::try_from(record.port).map_err(|_| "the port is out of range".to_string())?
            }
        };
        let tls = record.ssl_mode == "require";
        let mut headers = HeaderMap::new();
        if !record.password.is_empty() {
            let mut key = HeaderValue::from_str(&record.password)
                .map_err(|_| "the API key has characters a header cannot carry".to_string())?;
            key.set_sensitive(true);
            headers.insert("api-key", key);
        }
        let mut client = Client::builder()
            .default_headers(headers)
            .connect_timeout(CONNECT_TIMEOUT)
            // A redirect would carry the API key to another server.
            .redirect(reqwest::redirect::Policy::none());
        // A Kubernetes tunnel has no host; the forward is on this machine.
        let mut host = if record.host.is_empty() {
            "localhost".to_string()
        } else {
            record.host.clone()
        };
        if tunnel.is_some() {
            client = client.no_proxy();
            if tls && host.parse::<IpAddr>().is_err() {
                // Connect to the forward; TLS still checks the server's name.
                client = client.resolve(&host, SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
            } else {
                host = Ipv4Addr::LOCALHOST.to_string();
            }
        }
        if host.contains(':') && !host.starts_with('[') {
            host = format!("[{host}]");
        }
        let session = Self {
            client: client
                .build()
                .map_err(|error| format!("cannot set up HTTP: {error}"))?,
            base: format!("{}://{host}:{port}", if tls { "https" } else { "http" }),
            read_only: record.read_only,
            offsets: Mutex::default(),
            cancel: Notify::new(),
            closed: AtomicBool::new(false),
            tunnel,
        };
        // `/` answers without an API key; this does not.
        session.browse(Method::GET, "/collections", None).await?;
        Ok(session)
    }

    /// Sends a request of the app's own, within [`BROWSE_TIMEOUT`].
    async fn browse(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> Result<Json, String> {
        tokio::time::timeout(BROWSE_TIMEOUT, self.send(method, path, body))
            .await
            .map_err(|_| {
                self.closed.store(true, Ordering::Relaxed);
                "Qdrant did not answer within 30 seconds".to_string()
            })?
    }

    /// The `result` of a request, or the error Qdrant sent.
    async fn send(&self, method: Method, path: &str, body: Option<String>) -> Result<Json, String> {
        let url = Url::parse(&format!("{}{path}", self.base))
            .map_err(|error| format!("cannot use {path}: {error}"))?;
        let mut request = self.client.request(method, url);
        if let Some(body) = body {
            request = request.header(CONTENT_TYPE, "application/json").body(body);
        }
        let dropped = |error: reqwest::Error| {
            self.closed.store(true, Ordering::Relaxed);
            // The tunnel knows why; the client only saw the connection close.
            let failure = self.tunnel.as_ref().and_then(Tunnel::failure);
            failure.unwrap_or_else(|| super::with_causes(&error))
        };
        let response = request.send().await.map_err(dropped)?;
        let status = response.status();
        let text = response.text().await.map_err(dropped)?;
        let json = serde_json::from_str::<Json>(&text).ok();
        if !status.is_success() {
            let message = json
                .as_ref()
                .and_then(|json| json["status"]["error"].as_str())
                .unwrap_or(text.trim());
            return Err(if message.is_empty() {
                status.to_string()
            } else {
                message.to_string()
            });
        }
        Ok(match json {
            Some(Json::Object(mut answer)) if answer.contains_key("result") => {
                answer.remove("result").unwrap_or_default()
            }
            Some(json) => json,
            None => Json::String(text),
        })
    }

    /// Runs each request in `text`, stopping at the first error.
    pub async fn run(&self, text: String) -> Vec<StatementResult> {
        let requests = match parse(&text) {
            Ok(requests) => requests,
            Err((message, at)) => {
                return vec![StatementResult {
                    sql: String::new(),
                    outcome: Outcome::Error {
                        message,
                        position: Some(at),
                    },
                    elapsed: Duration::ZERO,
                }]
            }
        };
        let mut results = Vec::new();
        for request in requests {
            let started = Instant::now();
            let sql = format!("{} {}", request.method, request.path);
            let ran = if self.read_only && !request.reads() {
                Err(format!(
                    "the connection is read-only, and {sql} is not a read request"
                ))
            } else {
                tokio::select! {
                    ran = self.send(request.method, &request.path, request.body) => ran,
                    () = self.cancel.notified() => Err("cancelled".to_string()),
                }
            };
            let failed = ran.is_err();
            results.push(StatementResult {
                sql,
                outcome: match ran {
                    Ok(json) => Outcome::Rows(result_set(json)),
                    Err(message) => Outcome::Error {
                        message,
                        position: Some(request.at),
                    },
                },
                elapsed: started.elapsed(),
            });
            if failed {
                break;
            }
        }
        results
    }

    /// Sends one request that only reads, and returns its answer as JSON, plus
    /// whether a list in it was cut to `limit` items.
    pub async fn select_json(
        &self,
        text: &str,
        limit: usize,
    ) -> Result<(Vec<String>, bool), String> {
        let mut requests = parse(text).map_err(|(message, _)| message)?;
        let (Some(request), true) = (requests.pop(), requests.is_empty()) else {
            return Err("send exactly one request".to_string());
        };
        if !request.reads() {
            return Err(format!(
                "{} {} is not a read request",
                request.method, request.path
            ));
        }
        let mut answer = self
            .browse(request.method, &request.path, request.body)
            .await?;
        let truncated = cut(&mut answer, limit);
        let rows = match answer {
            Json::Array(items) => items.iter().map(Json::to_string).collect(),
            other => vec![other.to_string()],
        };
        Ok((rows, truncated))
    }

    /// Sends a write to the points of `table` and waits until it is applied.
    async fn write(
        &self,
        method: Method,
        table: &str,
        action: &str,
        body: Json,
    ) -> Result<(), String> {
        if self.read_only {
            return Err("the connection is read-only".to_string());
        }
        let path = format!("{}/points{action}?wait=true", collection_path(table));
        self.browse(method, &path, Some(body.to_string()))
            .await
            .map(|_| ())
    }

    /// Adds `rows` as points; a point that exists is an error.
    pub async fn insert(
        &self,
        table: &str,
        rows: &[&serde_json::Map<String, Json>],
    ) -> Result<u64, String> {
        let mut ids: Vec<&Json> = Vec::with_capacity(rows.len());
        for row in rows {
            // Qdrant would drop a field it does not know in silence.
            if let Some(name) = row
                .keys()
                .find(|name| !["id", "vector", "payload"].contains(&name.as_str()))
            {
                return Err(format!(
                    "unknown field {name}; use id, vector and payload, with the point's own fields in payload"
                ));
            }
            let id = row.get("id").ok_or("each row needs an id")?;
            if ids.contains(&id) {
                return Err(format!("the id {id} is there twice"));
            }
            ids.push(id);
        }
        if ids.is_empty() {
            return Err("rows is empty".to_string());
        }
        // Qdrant only knows upsert, which would replace these.
        // shortcut: a point added between this check and the write is replaced;
        // use update_mode insert_only once every supported Qdrant has it.
        let path = format!("{}/points", collection_path(table));
        let body = json!({ "ids": ids, "with_payload": false });
        let existing = self
            .browse(Method::POST, &path, Some(body.to_string()))
            .await?;
        let existing = existing.as_array().map_or(0, Vec::len);
        if existing > 0 {
            return Err(format!(
                "{existing} of the points exist already; nothing was written. Use update to change them"
            ));
        }
        self.write(Method::PUT, table, "", json!({ "points": rows }))
            .await?;
        Ok(rows.len() as u64)
    }

    /// Sets the payload fields in `set` on the points `filter` matches; other
    /// fields stay.
    pub async fn update(
        &self,
        table: &str,
        set: &serde_json::Map<String, Json>,
        filter: &str,
    ) -> Result<u64, String> {
        if set.is_empty() {
            return Err("set needs at least one payload field".to_string());
        }
        let filter = write_filter(filter)?;
        let count = self.count(table, &filter).await?;
        let body = json!({ "payload": set, "filter": filter });
        self.write(Method::POST, table, "/payload", body).await?;
        Ok(count)
    }

    /// Deletes the points `filter` matches.
    pub async fn delete(&self, table: &str, filter: &str) -> Result<u64, String> {
        let filter = write_filter(filter)?;
        let count = self.count(table, &filter).await?;
        self.write(Method::POST, table, "/delete", json!({ "filter": filter }))
            .await?;
        Ok(count)
    }

    /// How many points `filter` matches; Qdrant does not say what a write changed.
    async fn count(&self, table: &str, filter: &Json) -> Result<u64, String> {
        let path = format!("{}/points/count", collection_path(table));
        let body = json!({ "filter": filter, "exact": true });
        let counted = self
            .browse(Method::POST, &path, Some(body.to_string()))
            .await?;
        counted["count"]
            .as_u64()
            .ok_or_else(|| "Qdrant returned no count".to_string())
    }

    pub async fn tables(&self) -> Result<Vec<TableInfo>, String> {
        let listed = self.browse(Method::GET, "/collections", None).await?;
        let mut names: Vec<&str> = listed["collections"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|collection| collection["name"].as_str())
            .collect();
        names.sort_unstable();
        Ok(names
            .into_iter()
            .map(|name| TableInfo {
                table: TableRef {
                    schema: None,
                    name: name.to_string(),
                },
                kind: ObjectKind::Table,
                columns: columns()
                    .into_iter()
                    .map(|column| ColumnInfo {
                        nullable: column.name != "id",
                        name: column.name,
                        type_name: column.type_name,
                        default: None,
                        primary_key: false,
                    })
                    .collect(),
            })
            .collect())
    }

    pub async fn version(&self) -> Result<String, String> {
        let about = self.browse(Method::GET, "/", None).await?;
        let version = about["version"].as_str().unwrap_or_default();
        Ok(format!("Qdrant {version}"))
    }

    /// A page of the points of `table` that match `filter`, a Qdrant filter
    /// object. Vectors are left out: they are long, and the editor can ask.
    pub async fn page(
        &self,
        table: &TableRef,
        filter: &str,
        limit: usize,
        offset: usize,
    ) -> Result<ResultSet, String> {
        let filter = filter.trim();
        let mut body = json!({ "with_vector": false });
        if !filter.is_empty() {
            body["filter"] = serde_json::from_str(filter)
                .map_err(|error| format!("the filter is not valid JSON: {error}"))?;
        }
        let path = format!("{}/points/scroll", collection_path(&table.name));
        let scroll = |mut body: Json, limit: usize, payload: bool| {
            body["limit"] = limit.into();
            body["with_payload"] = payload.into();
            self.browse(Method::POST, &path, Some(body.to_string()))
        };

        let key = (table.name.clone(), filter.to_string());
        if offset == 0 {
            self.offsets.lock().unwrap().remove(&key);
        } else {
            let known = self
                .offsets
                .lock()
                .unwrap()
                .get(&key)
                .and_then(|offsets| offsets.get(&offset).cloned());
            let start = match known {
                Some(start) => start,
                // The session was opened again since the page before.
                None => scroll(body.clone(), offset, false).await?["next_page_offset"].take(),
            };
            if start.is_null() {
                return Ok(ResultSet {
                    columns: columns(),
                    ..ResultSet::default()
                });
            }
            body["offset"] = start;
        }

        let mut page = scroll(body, limit, true).await?;
        let Json::Array(points) = page["points"].take() else {
            return Err("Qdrant returned no points".to_string());
        };
        self.offsets
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .insert(offset + points.len(), page["next_page_offset"].take());
        Ok(ResultSet {
            columns: columns(),
            rows: points
                .into_iter()
                .map(|mut point| vec![cell(point["id"].take()), cell(point["payload"].take())])
                .collect(),
            truncated: false,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancel.notify_waiters();
    }
}

/// The request that describes a collection, by title.
pub fn structure_queries(table: &TableRef) -> Vec<(&'static str, String)> {
    vec![(
        "Collection",
        format!("GET {}", collection_path(&table.name)),
    )]
}

/// `/collections/{name}`, with the name percent-encoded.
fn collection_path(name: &str) -> String {
    let mut path = String::from("/collections/");
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            path.push(char::from(byte));
        } else {
            path.push_str(&format!("%{byte:02X}"));
        }
    }
    path
}

/// The columns of a point list.
fn columns() -> Vec<Column> {
    [("id", "point id"), ("payload", "json")]
        .map(|(name, type_name)| Column {
            name: name.to_string(),
            type_name: type_name.to_string(),
            numeric: false,
        })
        .to_vec()
}

/// The filter of a write. `{}` means every point; clauses that are all empty
/// would mean the same without saying so, and are refused.
fn write_filter(filter: &str) -> Result<Json, String> {
    let example = r#"such as {"must": [{"has_id": [1]}]}, or {} for every point"#;
    let filter: Json = serde_json::from_str(filter)
        .map_err(|error| format!("where must be a Qdrant filter, {example}: {error}"))?;
    let clauses = filter
        .as_object()
        .ok_or_else(|| format!("where must be a Qdrant filter, {example}"))?;
    let empty = |clause: &Json| clause.is_null() || clause.as_array().is_some_and(Vec::is_empty);
    if !clauses.is_empty() && clauses.values().all(empty) {
        return Err(format!("the filter has no conditions; write one {example}"));
    }
    Ok(filter)
}

fn cell(json: Json) -> Value {
    match json {
        Json::Null => None,
        Json::String(text) => Some(text),
        other => Some(other.to_string()),
    }
}

/// Cuts an answer, or the points in it, to `limit` items. A scroll then goes
/// on from the first point that was cut.
fn cut(answer: &mut Json, limit: usize) -> bool {
    let points = if answer.is_array() {
        answer.as_array_mut()
    } else {
        answer.get_mut("points").and_then(Json::as_array_mut)
    };
    let Some(points) = points.filter(|points| points.len() > limit) else {
        return false;
    };
    let next = points[limit].get("id").cloned().unwrap_or_default();
    points.truncate(limit);
    if let Some(offset) = answer.get_mut("next_page_offset") {
        *offset = next;
    }
    true
}

/// An answer as a table: a list, or the list of points or collections in it,
/// gives a row per item and a column per field. Anything else is one row.
fn result_set(mut json: Json) -> ResultSet {
    for list in ["points", "collections"] {
        if json.get(list).is_some_and(Json::is_array) {
            json = json[list].take();
        }
    }
    let mut items = match json {
        Json::Array(items) => items,
        other => vec![other],
    };
    let truncated = items.len() > ROW_LIMIT;
    items.truncate(ROW_LIMIT);

    let mut names: Vec<String> = Vec::new();
    let mut indexes: HashMap<String, usize> = HashMap::new();
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(items.len());
    for item in items {
        let fields = match item {
            Json::Object(fields) => fields,
            other => serde_json::Map::from_iter([("result".to_string(), other)]),
        };
        let mut row = vec![None; names.len()];
        for (name, value) in fields {
            let index = *indexes.entry(name).or_insert_with_key(|name| {
                names.push(name.clone());
                row.push(None);
                names.len() - 1
            });
            row[index] = cell(value);
        }
        rows.push(row);
    }
    for row in &mut rows {
        row.resize(names.len(), None);
    }
    let mut result = ResultSet {
        columns: names
            .into_iter()
            .map(|name| Column {
                name,
                type_name: String::new(),
                numeric: false,
            })
            .collect(),
        rows,
        truncated,
    };
    super::mark_numeric(&mut result);
    result
}

#[derive(Debug)]
struct Request {
    method: Method,
    path: String,
    body: Option<String>,
    /// Where it starts in the text it was parsed from.
    at: usize,
}

impl Request {
    /// Whether the request cannot change data. The path is read as the URL
    /// that will be sent, so `..` in it cannot hide where it leads.
    fn reads(&self) -> bool {
        if self.method == Method::GET {
            return true;
        }
        let Ok(url) = Url::parse(&format!("http://localhost{}", self.path)) else {
            return false;
        };
        let segments: Vec<&str> = url.path().split('/').skip(1).collect();
        self.method == Method::POST
            && match segments[..] {
                ["collections", _, "facet"] => true,
                ["collections", _, "points", ref rest @ ..] => {
                    READS.contains(&rest.join("/").as_str())
                }
                _ => false,
            }
    }
}

/// Whether `text` holds a request that may change data. Text that does not
/// parse counts, since this only decides whether to ask first.
pub fn writes(text: &str) -> bool {
    parse(text).map_or(true, |requests| {
        requests.iter().any(|request| !request.reads())
    })
}

/// The first thing in `text` that is not a request, and its byte offset.
pub fn check(text: &str) -> Option<(String, usize)> {
    parse(text).err()
}

/// `GET /path` as a method and a path.
fn request_line(line: &str) -> Option<(Method, &str)> {
    let (method, path) = line.split_once(char::is_whitespace)?;
    let method = [
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
    ]
    .into_iter()
    .find(|known| known.as_str().eq_ignore_ascii_case(method))?;
    let path = path.trim();
    path.starts_with('/').then_some((method, path))
}

/// The requests in `text`. Each starts at a line with a method and a path; the
/// lines up to the next one are its body. Lines that start with `#` are notes.
fn parse(text: &str) -> Result<Vec<Request>, (String, usize)> {
    let mut requests: Vec<Request> = Vec::new();
    // Of the request being read: its body's lines and where each starts.
    let mut lines: Vec<(usize, &str)> = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let at = start;
        start += line.len();
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if let Some((method, path)) = request_line(trimmed) {
            finish(text, &mut requests, &mut lines)?;
            requests.push(Request {
                method,
                path: path.to_string(),
                body: None,
                at: at + indent,
            });
        } else if requests.is_empty() {
            return Err((
                "start with a method and a path, such as GET /collections".to_string(),
                at + indent,
            ));
        } else {
            lines.push((at, line));
        }
    }
    finish(text, &mut requests, &mut lines)?;
    Ok(requests)
}

/// Gives the last request the body in `lines`, once it is valid JSON.
fn finish(
    text: &str,
    requests: &mut [Request],
    lines: &mut Vec<(usize, &str)>,
) -> Result<(), (String, usize)> {
    let lines = std::mem::take(lines);
    let (Some(request), false) = (requests.last_mut(), lines.is_empty()) else {
        return Ok(());
    };
    let body: String = lines.iter().map(|(_, line)| *line).collect();
    if let Err(error) = serde_json::from_str::<serde::de::IgnoredAny>(&body) {
        let (start, _) = lines[(error.line().max(1) - 1).min(lines.len() - 1)];
        let mut at = (start + error.column().max(1) - 1).min(text.len());
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        return Err((format!("the body is not valid JSON: {error}"), at));
    }
    request.body = Some(body);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_requests_with_their_bodies() {
        let text = "# all\nGET /collections\n\npost /collections/a/points/scroll\n{\n  # few\n  \"limit\": 2\n}\n";
        let requests = parse(text).expect("requests");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/collections");
        assert_eq!(requests[0].body, None);
        assert_eq!(requests[1].method, Method::POST);
        assert_eq!(&text[requests[1].at..][..4], "post");
        let body = requests[1].body.as_deref().expect("a body");
        assert_eq!(
            serde_json::from_str::<Json>(body).expect("json"),
            json!({ "limit": 2 })
        );
    }

    #[test]
    fn points_at_what_is_wrong() {
        assert_eq!(check("  hello").map(|(_, at)| at), Some(2));
        // A path that names another host is not a path.
        assert!(check("GET http://example.com/").is_some());
        let text = "POST /a\n# note\n{\n  \"值\": x\n}";
        let (_, at) = check(text).expect("an error");
        assert_eq!(&text[at..=at], "x");
    }

    #[test]
    fn only_known_reads_count_as_reading() {
        assert!(!writes(
            "GET /collections\nPOST /collections/a/points/query"
        ));
        assert!(!writes("POST /collections/a/points\n{\"ids\": [1]}"));
        assert!(!writes("POST /collections/a/points/count?timeout=5"));
        for request in [
            "PUT /collections/a/points",
            "DELETE /collections/a",
            "POST /collections/a/points/delete",
            "POST /collections/a/points/delete?x=/points/scroll",
            "POST /collections/a/points/scroll/../delete",
            "POST /collections/a/points/scroll/%2e%2e/delete",
            "POST /collections/aliases",
            "nonsense",
        ] {
            assert!(writes(request), "{request}");
        }
    }

    #[test]
    fn lists_become_rows_with_every_field() {
        let result = result_set(json!({
            "points": [{ "id": 1, "score": 0.5 }, { "id": 2, "payload": { "a": null } }],
            "next_page_offset": null,
        }));
        let names: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "score", "payload"]);
        let text = |value: &str| Some(value.to_string());
        assert_eq!(
            result.rows,
            [
                vec![text("1"), text("0.5"), None],
                vec![text("2"), None, text(r#"{"a":null}"#)],
            ]
        );
        assert_eq!(result_set(json!(true)).rows, [vec![text("true")]]);
        assert!(result_set(json!([])).rows.is_empty());
    }

    #[test]
    fn only_a_bare_filter_means_every_point() {
        assert!(write_filter("{}").is_ok());
        assert!(write_filter(r#"{"must":[{"has_id":[1]}]}"#).is_ok());
        for filter in ["1=1", "null", "[]", r#"{"must":[]}"#, r#"{"should":null}"#] {
            assert!(write_filter(filter).is_err(), "{filter}");
        }
    }

    #[test]
    fn a_cut_scroll_goes_on_from_the_first_point_left_out() {
        let mut answer = json!({
            "points": [{ "id": 1 }, { "id": 2 }, { "id": 3 }],
            "next_page_offset": null,
        });
        assert!(!cut(&mut answer, 3));
        assert!(cut(&mut answer, 2));
        assert_eq!(
            answer,
            json!({ "points": [{ "id": 1 }, { "id": 2 }], "next_page_offset": 3 })
        );
        // Not every list holds objects.
        let mut answer = json!([1, 2]);
        assert!(cut(&mut answer, 1));
        assert_eq!(answer, json!([1]));
    }

    #[test]
    fn collection_names_stay_one_path_segment() {
        assert_eq!(
            collection_path("a b/../c?"),
            "/collections/a%20b%2F..%2Fc%3F"
        );
    }
}
