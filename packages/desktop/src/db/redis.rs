//! Redis. Its numbered databases stand in for tables, their keys for rows,
//! and the editor runs one command per line.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use redis::aio::MultiplexedConnection;
use redis::io::AsyncDNSResolver;
use redis::{
    AsyncConnectionConfig, Client, Cmd, ConnectionAddr, IntoConnectionInfo as _,
    RedisConnectionInfo, RedisError, RedisFuture, RedisResult, Value as Reply,
};
use serde_json::Value as Json;
use shared::DbConnectionRecord;
use tokio::sync::{Mutex, Notify};

use super::tunnel::{self, Tunnel};
use super::{
    mark_numeric, Column, ColumnInfo, ObjectKind, Outcome, ResultSet, StatementResult, TableInfo,
    TableRef, Value, PAGE_SIZE, ROW_LIMIT,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the server may take to answer while browsing. Commands from the
/// editor may block for as long as the user lets them.
const BROWSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Keys one update may change; it reads and writes them in one transaction.
const MAX_UPDATE_KEYS: usize = 1_000;

/// Keys the server looks at per SCAN step.
const SCAN_COUNT: usize = 1_000;

/// How much of a value the key list shows; the size column has the full size.
const PREVIEW_BYTES: usize = 16 * 1024;
const PREVIEW_ITEMS: usize = 100;

/// The request that describes a database, by title.
pub fn structure_queries() -> Vec<(&'static str, String)> {
    vec![("Keyspace", "INFO keyspace".to_string())]
}

/// Commands that cannot change data. Anything else is refused on a read-only
/// connection, so a command missing here is safe, only inconvenient.
const READS: &[&str] = &[
    "BITCOUNT",
    "BITFIELD_RO",
    "BITPOS",
    "COMMAND",
    "DBSIZE",
    "DISCARD",
    "DUMP",
    "ECHO",
    "EVALSHA_RO",
    "EVAL_RO",
    "EXEC",
    "EXISTS",
    "EXPIRETIME",
    "FCALL_RO",
    "FT.INFO",
    "FT.SEARCH",
    "GEODIST",
    "GEOHASH",
    "GEOPOS",
    "GEORADIUSBYMEMBER_RO",
    "GEORADIUS_RO",
    "GEOSEARCH",
    "GET",
    "GETBIT",
    "GETRANGE",
    "HEXISTS",
    "HEXPIRETIME",
    "HGET",
    "HGETALL",
    "HKEYS",
    "HLEN",
    "HMGET",
    "HPEXPIRETIME",
    "HPTTL",
    "HRANDFIELD",
    "HSCAN",
    "HSTRLEN",
    "HTTL",
    "HVALS",
    "INFO",
    "JSON.ARRLEN",
    "JSON.GET",
    "JSON.MGET",
    "JSON.OBJKEYS",
    "JSON.OBJLEN",
    "JSON.STRLEN",
    "JSON.TYPE",
    "KEYS",
    "LASTSAVE",
    "LCS",
    "LINDEX",
    "LLEN",
    "LPOS",
    "LRANGE",
    "MGET",
    "MULTI",
    "OBJECT",
    "PEXPIRETIME",
    "PFCOUNT",
    "PING",
    "PTTL",
    "PUBSUB",
    "RANDOMKEY",
    "SCAN",
    "SCARD",
    "SDIFF",
    "SELECT",
    "SINTER",
    "SINTERCARD",
    "SISMEMBER",
    "SMEMBERS",
    "SMISMEMBER",
    "SORT_RO",
    "SRANDMEMBER",
    "SSCAN",
    "STRLEN",
    "SUBSTR",
    "SUNION",
    "TIME",
    "TTL",
    "TYPE",
    "UNWATCH",
    "WATCH",
    "XINFO",
    "XLEN",
    "XPENDING",
    "XRANGE",
    "XREAD",
    "XREVRANGE",
    "ZCARD",
    "ZCOUNT",
    "ZDIFF",
    "ZINTER",
    "ZINTERCARD",
    "ZLEXCOUNT",
    "ZMSCORE",
    "ZRANDMEMBER",
    "ZRANGE",
    "ZRANGEBYLEX",
    "ZRANGEBYSCORE",
    "ZRANK",
    "ZREVRANGE",
    "ZREVRANGEBYLEX",
    "ZREVRANGEBYSCORE",
    "ZREVRANK",
    "ZSCAN",
    "ZSCORE",
    "ZUNION",
];

/// Commands that turn the connection into a stream or change its protocol,
/// after which replies no longer pair up with commands.
const UNSUPPORTED: &[&str] = &[
    "HELLO",
    "MONITOR",
    "PSUBSCRIBE",
    "PSYNC",
    "QUIT",
    "SSUBSCRIBE",
    "SUBSCRIBE",
    "SYNC",
];

pub struct RedisSession {
    address: ConnectionAddr,
    login: RedisConnectionInfo,
    /// The database the editor starts in.
    database: i64,
    read_only: bool,
    /// One connection per database for browsing, so that `SELECT` or `MULTI`
    /// in the editor cannot change what a table tab reads.
    browsers: Mutex<HashMap<i64, MultiplexedConnection>>,
    scans: Mutex<HashMap<i64, Scan>>,
    /// The editor's connection; `None` until it is needed.
    console: Mutex<Option<MultiplexedConnection>>,
    cancel: Notify,
    closed: AtomicBool,
    /// The forward every connection goes through; closes with the session.
    tunnel: Option<Tunnel>,
}

impl fmt::Debug for RedisSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RedisSession")
            .finish_non_exhaustive()
    }
}

/// The keys found so far for a pattern. SCAN may return a key twice and has no
/// offsets, so pages are cut from this list.
#[derive(Default)]
struct Scan {
    pattern: String,
    cursor: u64,
    done: bool,
    keys: Vec<Vec<u8>>,
    seen: HashSet<Vec<u8>>,
}

/// Sends every connection to the tunnel's local port, while TLS still checks
/// the server's own name.
struct Loopback;

impl AsyncDNSResolver for Loopback {
    fn resolve<'a, 'b: 'a>(
        &'a self,
        _host: &'b str,
        port: u16,
    ) -> RedisFuture<'a, Box<dyn Iterator<Item = SocketAddr> + Send + 'a>> {
        Box::pin(async move {
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            Ok(Box::new(std::iter::once(address)) as Box<dyn Iterator<Item = SocketAddr> + Send>)
        })
    }
}

impl RedisSession {
    pub async fn open(record: &DbConnectionRecord) -> Result<Self, String> {
        let database = match record.database.as_str() {
            "" => 0,
            number => number
                .parse::<u32>()
                .map_err(|_| "the Redis database must be a number".to_string())?
                .into(),
        };
        let tunnel = tunnel::open(record).await?;
        let port = match &tunnel {
            Some(tunnel) => tunnel.port,
            None => {
                u16::try_from(record.port).map_err(|_| "the port is out of range".to_string())?
            }
        };
        // A Kubernetes tunnel has no host; the forward is on this machine.
        let host = if record.host.is_empty() {
            "localhost".to_string()
        } else {
            record.host.clone()
        };
        let address = if record.ssl_mode == "require" {
            ConnectionAddr::TcpTls {
                host,
                port,
                insecure: false,
                tls_params: None,
            }
        } else {
            ConnectionAddr::Tcp(host, port)
        };
        let mut login = RedisConnectionInfo::default();
        if !record.username.is_empty() {
            login = login.set_username(&record.username);
        }
        if !record.password.is_empty() {
            login = login.set_password(&record.password);
        }
        let session = Self {
            address,
            login,
            database,
            read_only: record.read_only,
            browsers: Mutex::default(),
            scans: Mutex::default(),
            console: Mutex::default(),
            cancel: Notify::new(),
            closed: AtomicBool::new(false),
            tunnel,
        };
        session.browser(database).await?;
        Ok(session)
    }

    async fn connect(
        &self,
        database: i64,
        response_timeout: Option<Duration>,
    ) -> Result<MultiplexedConnection, String> {
        let info = self
            .address
            .clone()
            .into_connection_info()
            .map_err(|error| error.to_string())?
            .set_redis_settings(self.login.clone().set_db(database));
        let client = Client::open(info).map_err(|error| error.to_string())?;
        let mut config = AsyncConnectionConfig::new()
            .set_connection_timeout(Some(CONNECT_TIMEOUT))
            .set_response_timeout(response_timeout);
        if self.tunnel.is_some() {
            config = config.set_dns_resolver(Loopback);
        }
        // Covers signing in too: a forward that leads nowhere accepts the
        // connection and never answers.
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            client.get_multiplexed_async_connection_with_config(&config),
        )
        .await
        .map_err(|_| "Redis did not answer within 15 seconds".to_string())
        .and_then(|connected| connected.map_err(|error| error.to_string()))
        // The tunnel knows why; the client only saw the connection close.
        .map_err(|error| {
            self.closed.store(true, Ordering::Relaxed);
            let failure = self.tunnel.as_ref().and_then(Tunnel::failure);
            failure.unwrap_or(error)
        })
    }

    /// The browsing connection of `database`.
    async fn browser(&self, database: i64) -> Result<MultiplexedConnection, String> {
        let mut browsers = self.browsers.lock().await;
        if let Some(connection) = browsers.get(&database) {
            return Ok(connection.clone());
        }
        let connection = self.connect(database, Some(BROWSE_TIMEOUT)).await?;
        browsers.insert(database, connection.clone());
        Ok(connection)
    }

    /// `error` as text; one that ended the connection closes the session.
    fn failure(&self, error: &RedisError) -> String {
        if error.is_unrecoverable_error() || error.is_timeout() {
            self.closed.store(true, Ordering::Relaxed);
        }
        error.to_string()
    }

    /// Runs each line of `text` as a command, stopping at the first error.
    pub async fn run(&self, text: String) -> Vec<StatementResult> {
        let commands = match parse(&text) {
            Ok(commands) => commands,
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
        for command in commands {
            let started = Instant::now();
            let ran = tokio::select! {
                ran = self.execute(&command) => ran,
                () = self.cancel.notified() => {
                    // The server may still be blocked on the command; leave
                    // that connection behind.
                    *self.console.lock().await = None;
                    Err("cancelled".to_string())
                }
            };
            let failed = ran.is_err();
            results.push(StatementResult {
                sql: command.text,
                outcome: ran.unwrap_or_else(|message| Outcome::Error {
                    message,
                    position: Some(command.at),
                }),
                elapsed: started.elapsed(),
            });
            if failed {
                break;
            }
        }
        results
    }

    async fn execute(&self, command: &Command) -> Result<Outcome, String> {
        let reply = self.send(command).await?;
        Ok(Outcome::Rows(result_set(&command.name(), reply)))
    }

    /// Sends one command on the editor's connection.
    async fn send(&self, command: &Command) -> Result<Reply, String> {
        let name = command.name();
        let replies_off = name == "CLIENT"
            && command
                .args
                .get(1)
                .is_some_and(|word| word.eq_ignore_ascii_case(b"reply"));
        if replies_off || UNSUPPORTED.contains(&name.as_str()) {
            return Err(format!("{name} cannot run in the editor"));
        }
        if self.read_only && !command.reads() {
            return Err(format!(
                "the connection is read-only, and {name} is not a read command"
            ));
        }
        let mut console = self.console.lock().await;
        let connection = match console.as_mut() {
            Some(connection) => connection,
            None => console.insert(self.connect(self.database, None).await?),
        };
        let mut request = Cmd::new();
        for arg in &command.args {
            request.arg(arg.as_slice());
        }
        request
            .query_async::<Reply>(connection)
            .await
            .map_err(|error| self.failure(&error))
    }

    /// Runs commands that only read, and returns up to `limit` rows of the last
    /// one as JSON objects, plus whether more rows existed. Earlier lines are
    /// for `SELECT`, which picks the database.
    pub async fn select_json(
        &self,
        text: String,
        limit: usize,
    ) -> Result<(Vec<String>, bool), String> {
        let commands = parse(&text).map_err(|(message, _)| message)?;
        if let Some(command) = commands.iter().find(|command| !command.reads()) {
            return Err(format!("{} is not a read command", command.name()));
        }
        if commands.iter().any(|command| command.name() == "KEYS") {
            return Err("KEYS blocks the server while it runs; use SCAN with MATCH".to_string());
        }
        let last = commands.last().ok_or("there is no command to run")?;
        let run = async {
            let mut reply = Reply::Nil;
            for command in &commands {
                reply = self.send(command).await?;
            }
            Ok::<_, String>(reply)
        };
        // XREAD can block for as long as it likes.
        let reply = tokio::time::timeout(BROWSE_TIMEOUT, run)
            .await
            .map_err(|_| "Redis did not answer within 30 seconds".to_string())??;
        let mut rows: Vec<Json> = match reply {
            Reply::Array(items) if last.name() == "HGETALL" => {
                let mut items = items.into_iter().map(json);
                std::iter::from_fn(|| Some((items.next()?, items.next()?)))
                    .map(|(field, value)| serde_json::json!({ "field": field, "value": value }))
                    .collect()
            }
            Reply::Array(items) | Reply::Set(items) => items
                .into_iter()
                .map(|item| serde_json::json!({ "result": json(item) }))
                .collect(),
            reply => vec![serde_json::json!({ "result": json(reply) })],
        };
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        Ok((rows.iter().map(Json::to_string).collect(), truncated))
    }

    /// A connection of its own to the database `table` names, for a write:
    /// `WATCH` belongs to a connection.
    async fn writer(&self, table: &str) -> Result<(i64, MultiplexedConnection), String> {
        if self.read_only {
            return Err("the connection is read-only".to_string());
        }
        let database =
            database_number(table).ok_or_else(|| format!("{table} is not a Redis database"))?;
        let connection = self.connect(database, Some(BROWSE_TIMEOUT)).await?;
        Ok((database, connection))
    }

    /// Creates a key for each of `rows`, all or none; a key that exists is an
    /// error.
    pub async fn insert(
        &self,
        table: &str,
        rows: &[&serde_json::Map<String, Json>],
    ) -> Result<u64, String> {
        let mut pipe = redis::pipe();
        pipe.atomic();
        let mut keys = HashSet::new();
        for row in rows {
            only_fields(row, &["key", "value", "type", "ttl"])?;
            let key = row
                .get("key")
                .and_then(Json::as_str)
                .ok_or("each row needs a key")?;
            if !keys.insert(key) {
                return Err(format!("the key {key} is there twice"));
            }
            let value = row.get("value").ok_or("each row needs a value")?;
            let kind = match row.get("type") {
                Some(kind) => kind.as_str().ok_or("type must be a string")?,
                None if value.is_object() => "hash",
                None if value.is_array() => "list",
                None => "string",
            };
            write_value(&mut pipe, kind, key.as_bytes(), value)?;
            if let Some(ttl) = row.get("ttl") {
                write_ttl(&mut pipe, key.as_bytes(), ttl)?;
            }
        }
        if keys.is_empty() {
            return Err("rows is empty".to_string());
        }
        let (_, mut connection) = self.writer(table).await?;
        let (mut watch, mut exists) = (redis::cmd("WATCH"), redis::cmd("EXISTS"));
        for key in &keys {
            watch.arg(key);
            exists.arg(key);
        }
        watch
            .query_async::<()>(&mut connection)
            .await
            .map_err(|error| self.failure(&error))?;
        let existing = exists
            .query_async::<u64>(&mut connection)
            .await
            .map_err(|error| self.failure(&error))?;
        if existing > 0 {
            return Err(format!(
                "{existing} of the keys exist already; nothing was written. Use update to change them"
            ));
        }
        self.commit(&pipe, &mut connection).await?;
        Ok(keys.len() as u64)
    }

    /// Gives every key that matches `pattern` the value or TTL in `set`, all or
    /// none. Fields of a hash and members of a sorted set that `set` leaves out
    /// stay; other values are replaced. The TTL stays unless `set` has one.
    pub async fn update(
        &self,
        table: &str,
        set: &serde_json::Map<String, Json>,
        pattern: &str,
    ) -> Result<u64, String> {
        only_fields(set, &["value", "ttl"])?;
        if set.is_empty() {
            return Err("set needs a value or a ttl".to_string());
        }
        let (database, mut connection) = self.writer(table).await?;
        let keys = self
            .matching(&mut connection, database, pattern, MAX_UPDATE_KEYS + 1)
            .await?;
        if keys.len() > MAX_UPDATE_KEYS {
            return Err(format!(
                "more than {MAX_UPDATE_KEYS} keys match; narrow the pattern"
            ));
        }
        if keys.is_empty() {
            return Ok(0);
        }
        let mut watch = redis::cmd("WATCH");
        let mut facts = redis::pipe();
        for key in &keys {
            watch.arg(key.as_slice());
            facts.cmd("TYPE").arg(key.as_slice());
            facts.cmd("PTTL").arg(key.as_slice());
        }
        watch
            .query_async::<()>(&mut connection)
            .await
            .map_err(|error| self.failure(&error))?;
        let facts = facts
            .query_async::<Vec<Reply>>(&mut connection)
            .await
            .map_err(|error| self.failure(&error))?;

        let mut pipe = redis::pipe();
        pipe.atomic();
        let mut count = 0;
        for (key, facts) in keys.iter().zip(facts.chunks(2)) {
            let [Reply::SimpleString(kind), Reply::Int(ttl)] = facts else {
                return Err("Redis sent an unexpected reply".to_string());
            };
            if kind == "none" {
                continue;
            }
            count += 1;
            if let Some(value) = set.get("value") {
                let replaced = matches!(kind.as_str(), "list" | "set");
                if replaced {
                    pipe.cmd("DEL").arg(key.as_slice());
                }
                write_value(&mut pipe, kind, key, value)?;
                if *ttl > 0 && (replaced || kind == "string") {
                    pipe.cmd("PEXPIRE").arg(key.as_slice()).arg(*ttl);
                }
            }
            if let Some(ttl) = set.get("ttl") {
                write_ttl(&mut pipe, key, ttl)?;
            }
        }
        if count > 0 {
            self.commit(&pipe, &mut connection).await?;
        }
        Ok(count)
    }

    /// Deletes every key that matches `pattern`, and returns how many.
    pub async fn delete(&self, table: &str, pattern: &str) -> Result<u64, String> {
        let (database, mut connection) = self.writer(table).await?;
        let keys = self
            .matching(&mut connection, database, pattern, usize::MAX)
            .await?;
        let mut deleted = 0;
        for keys in keys.chunks(SCAN_COUNT) {
            let mut unlink = redis::cmd("UNLINK");
            for key in keys {
                unlink.arg(key.as_slice());
            }
            deleted += unlink
                .query_async::<u64>(&mut connection)
                .await
                .map_err(|error| {
                    let message = self.failure(&error);
                    format!("{message} ({deleted} keys were deleted before that)")
                })?;
        }
        Ok(deleted)
    }

    /// The keys that match `pattern`, `limit` at most. A pattern without
    /// `*`, `?`, `[` or `\` is one key, and needs no scan.
    async fn matching(
        &self,
        connection: &mut MultiplexedConnection,
        database: i64,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, String> {
        if pattern.contains(['*', '?', '[', '\\']) {
            self.keys(connection, database, pattern, limit, 0).await
        } else {
            Ok(vec![pattern.as_bytes().to_vec()])
        }
    }

    /// Runs a transaction whose keys are watched.
    async fn commit(
        &self,
        pipe: &redis::Pipeline,
        connection: &mut MultiplexedConnection,
    ) -> Result<(), String> {
        pipe.query_async::<Option<Vec<Reply>>>(connection)
            .await
            .map_err(|error| self.failure(&error))?
            .map(|_| ())
            .ok_or_else(|| {
                "the keys changed at the same moment; nothing was written, try again".to_string()
            })
    }

    /// The databases that hold keys, and the one the connection names.
    pub async fn tables(&self) -> Result<Vec<TableInfo>, String> {
        let mut connection = self.browser(self.database).await?;
        let keyspace = redis::cmd("INFO")
            .arg("keyspace")
            .query_async::<String>(&mut connection)
            .await
            .map_err(|error| self.failure(&error))?;
        // `db0:keys=12,expires=0,avg_ttl=0`
        let mut databases: BTreeSet<i64> = keyspace
            .lines()
            .filter_map(|line| database_number(line.split(':').next()?))
            .collect();
        databases.insert(self.database);
        Ok(databases
            .into_iter()
            .map(|database| TableInfo {
                table: TableRef {
                    schema: None,
                    name: format!("db{database}"),
                },
                kind: ObjectKind::Table,
                columns: columns()
                    .into_iter()
                    .map(|column| ColumnInfo {
                        nullable: column.name != "key" && column.name != "type",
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
        let mut connection = self.browser(self.database).await?;
        let info = redis::cmd("INFO")
            .arg("server")
            .query_async::<String>(&mut connection)
            .await
            .map_err(|error| self.failure(&error))?;
        let version = info
            .lines()
            .find_map(|line| line.strip_prefix("redis_version:"));
        Ok(format!("Redis {}", version.unwrap_or_default().trim()))
    }

    /// A page of the keys of `table` that match the glob `pattern`.
    pub async fn page(
        &self,
        table: &TableRef,
        pattern: &str,
        limit: usize,
        offset: usize,
    ) -> Result<ResultSet, String> {
        let database = database_number(&table.name)
            .ok_or_else(|| format!("{} is not a Redis database", table.name))?;
        let mut connection = self.browser(database).await?;
        let keys = self
            .keys(&mut connection, database, pattern.trim(), limit, offset)
            .await?;
        let mut rows = Vec::with_capacity(keys.len());
        for keys in keys.chunks(PAGE_SIZE) {
            self.read(&mut connection, keys, &mut rows).await?;
        }
        Ok(ResultSet {
            columns: columns(),
            rows,
            truncated: false,
        })
    }

    async fn keys(
        &self,
        connection: &mut MultiplexedConnection,
        database: i64,
        pattern: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Vec<u8>>, String> {
        let mut scans = self.scans.lock().await;
        let scan = scans.entry(database).or_default();
        if offset == 0 || scan.pattern != pattern {
            *scan = Scan {
                pattern: pattern.to_string(),
                ..Scan::default()
            };
        }
        let end = offset + limit;
        while !scan.done && scan.keys.len() < end {
            let mut step = redis::cmd("SCAN");
            step.arg(scan.cursor);
            if !pattern.is_empty() {
                step.arg("MATCH").arg(pattern);
            }
            step.arg("COUNT").arg(SCAN_COUNT);
            let (cursor, found) = step
                .query_async::<(u64, Vec<Vec<u8>>)>(connection)
                .await
                .map_err(|error| self.failure(&error))?;
            for key in found {
                if scan.seen.insert(key.clone()) {
                    scan.keys.push(key);
                }
            }
            scan.cursor = cursor;
            scan.done = cursor == 0;
        }
        let end = end.min(scan.keys.len());
        Ok(scan.keys[offset.min(end)..end].to_vec())
    }

    /// Adds a row for each of `keys`. A key that is gone by now keeps its row,
    /// with the type `none`, so that offsets still count keys.
    async fn read(
        &self,
        connection: &mut MultiplexedConnection,
        keys: &[Vec<u8>],
        rows: &mut Vec<Vec<Value>>,
    ) -> Result<(), String> {
        let mut pipe = redis::pipe();
        for key in keys {
            pipe.cmd("TYPE")
                .arg(key.as_slice())
                .cmd("TTL")
                .arg(key.as_slice());
        }
        // The replies come flat: a type, then a TTL, for each key.
        let replies = pipe
            .query_async::<Vec<Reply>>(connection)
            .await
            .map_err(|error| self.failure(&error))?;
        if replies.len() != keys.len() * 2 {
            return Err("Redis sent an unexpected number of replies".to_string());
        }
        let facts: Vec<(String, i64)> = replies
            .chunks(2)
            .map(|pair| match pair {
                [Reply::SimpleString(kind), Reply::Int(ttl)] => (kind.clone(), *ttl),
                [Reply::BulkString(kind), Reply::Int(ttl)] => {
                    (String::from_utf8_lossy(kind).into_owned(), *ttl)
                }
                _ => ("none".to_string(), -2),
            })
            .collect();

        let mut pipe = redis::pipe();
        // A key can change its type in between; that costs its value only.
        pipe.ignore_errors();
        for (key, (kind, _)) in keys.iter().zip(&facts) {
            if let Some((size, value)) = preview_commands(kind, key) {
                pipe.add_command(size).add_command(value);
            }
        }
        let mut replies = if pipe.is_empty() {
            Vec::new()
        } else {
            pipe.query_async::<Vec<RedisResult<Reply>>>(connection)
                .await
                .map_err(|error| self.failure(&error))?
        }
        .into_iter();

        for (key, (kind, ttl)) in keys.iter().zip(facts) {
            let (mut size, mut value) = (None, None);
            if preview_commands(&kind, key).is_some() {
                if let Some(Ok(Reply::Int(count))) = replies.next() {
                    size = Some(count);
                }
                if let Some(Ok(reply)) = replies.next() {
                    value = preview(&kind, reply, size);
                }
            }
            rows.push(vec![
                Some(text(key)),
                Some(kind),
                // -1 never expires, -2 is gone.
                (ttl >= 0).then(|| ttl.to_string()),
                size.map(|size| size.to_string()),
                value,
            ]);
        }
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancel.notify_waiters();
    }
}

/// Refuses a field that would otherwise be dropped in silence.
fn only_fields(object: &serde_json::Map<String, Json>, known: &[&str]) -> Result<(), String> {
    match object.keys().find(|name| !known.contains(&name.as_str())) {
        Some(name) => Err(format!("unknown field {name}; use {}", known.join(", "))),
        None => Ok(()),
    }
}

/// Adds the command that writes `value` to a key of type `kind`.
fn write_value(
    pipe: &mut redis::Pipeline,
    kind: &str,
    key: &[u8],
    value: &Json,
) -> Result<(), String> {
    let text = |value: &Json| plain(value.clone());
    match (kind, value) {
        ("string", value) if !value.is_null() => {
            pipe.cmd("SET").arg(key).arg(text(value));
        }
        ("list" | "set", Json::Array(items)) if !items.is_empty() => {
            let command = pipe.cmd(if kind == "list" { "RPUSH" } else { "SADD" });
            command.arg(key);
            for item in items {
                command.arg(text(item));
            }
        }
        ("hash", Json::Object(fields)) if !fields.is_empty() => {
            let command = pipe.cmd("HSET").arg(key);
            for (field, value) in fields {
                command.arg(field).arg(text(value));
            }
        }
        ("zset", Json::Object(members))
            if !members.is_empty() && members.values().all(Json::is_number) =>
        {
            let command = pipe.cmd("ZADD").arg(key);
            for (member, score) in members {
                command.arg(text(score)).arg(member);
            }
        }
        ("string" | "list" | "set" | "hash" | "zset", _) => {
            return Err(format!(
                "the value does not fit a {kind}: a string takes text or a number, a list or set \
                 a filled array, a hash {{field: value}}, a zset {{member: score}}"
            ))
        }
        _ => return Err(format!("cannot write a value of type {kind}")),
    }
    Ok(())
}

/// Adds the command that sets a TTL in seconds, or takes it away for `null`.
fn write_ttl(pipe: &mut redis::Pipeline, key: &[u8], ttl: &Json) -> Result<(), String> {
    match ttl {
        Json::Null => pipe.cmd("PERSIST").arg(key),
        // EXPIRE with 0 or less deletes the key.
        ttl => match ttl.as_i64() {
            Some(seconds @ 1..) => pipe.cmd("EXPIRE").arg(key).arg(seconds),
            _ => return Err("ttl must be a number of seconds from 1, or null".to_string()),
        },
    };
    Ok(())
}

/// `db3` as 3.
fn database_number(name: &str) -> Option<i64> {
    Some(name.strip_prefix("db")?.parse::<u32>().ok()?.into())
}

/// The columns of a key list.
fn columns() -> Vec<Column> {
    [
        ("key", "string", false),
        ("type", "string", false),
        ("ttl", "seconds", true),
        ("size", "integer", true),
        ("value", "", false),
    ]
    .map(|(name, type_name, numeric)| Column {
        name: name.to_string(),
        type_name: type_name.to_string(),
        numeric,
    })
    .to_vec()
}

/// The commands that read the size and the start of a value of type `kind`;
/// `None` for the types of modules.
fn preview_commands(kind: &str, key: &[u8]) -> Option<(Cmd, Cmd)> {
    let command = |name: &str| {
        let mut command = redis::cmd(name);
        command.arg(key);
        command
    };
    let (size, mut value) = match kind {
        "string" => ("STRLEN", command("GETRANGE")),
        "list" => ("LLEN", command("LRANGE")),
        "set" => ("SCARD", command("SSCAN")),
        "hash" => ("HLEN", command("HSCAN")),
        "zset" => ("ZCARD", command("ZRANGE")),
        "stream" => ("XLEN", command("XRANGE")),
        _ => return None,
    };
    match kind {
        "string" => value.arg(0).arg(PREVIEW_BYTES - 1),
        "list" => value.arg(0).arg(PREVIEW_ITEMS - 1),
        "zset" => value.arg(0).arg(PREVIEW_ITEMS - 1).arg("WITHSCORES"),
        "stream" => value.arg("-").arg("+").arg("COUNT").arg(PREVIEW_ITEMS),
        _ => value.arg(0).arg("COUNT").arg(PREVIEW_ITEMS),
    };
    Some((command(size), value))
}

/// The start of a value as one cell: a string as it is, the rest as JSON.
fn preview(kind: &str, reply: Reply, size: Option<i64>) -> Value {
    let reply = match (kind, reply) {
        ("string", Reply::BulkString(mut bytes)) => {
            let cut = size.is_some_and(|size| size > bytes.len() as i64);
            if !cut {
                return Some(text(&bytes));
            }
            // The cut may fall inside a character.
            if let Err(error) = std::str::from_utf8(&bytes) {
                if error.error_len().is_none() {
                    bytes.truncate(error.valid_up_to());
                }
            }
            return Some(format!("{}…", text(&bytes)));
        }
        // SSCAN and HSCAN answer `[cursor, items]`.
        ("set" | "hash", Reply::Array(mut parts)) if parts.len() == 2 => parts.remove(1),
        (_, reply) => reply,
    };
    let json = match (kind, reply) {
        ("hash" | "zset", Reply::Array(items)) => pairs(items),
        ("set", Reply::Array(mut items)) => {
            // Small sets come back whole, whatever COUNT asks for.
            items.truncate(PREVIEW_ITEMS);
            json(Reply::Array(items))
        }
        (_, reply) => json(reply),
    };
    Some(json.to_string())
}

/// `[field, value, field, value]` as an object, cut at the preview's length.
fn pairs(items: Vec<Reply>) -> Json {
    let mut items = items.into_iter();
    let mut object = serde_json::Map::new();
    while let (Some(field), Some(value)) = (items.next(), items.next()) {
        if object.len() == PREVIEW_ITEMS {
            break;
        }
        object.insert(plain(json(field)), json(value));
    }
    Json::Object(object)
}

/// Bytes as text; what is not UTF-8 the way redis-cli prints it, which the
/// editor also reads back.
fn text(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    let mut quoted = String::from("\"");
    for &byte in bytes {
        match byte {
            b'"' | b'\\' => quoted.extend(['\\', char::from(byte)]),
            b' '..=b'~' => quoted.push(char::from(byte)),
            _ => quoted.push_str(&format!("\\x{byte:02x}")),
        }
    }
    quoted.push('"');
    quoted
}

fn json(reply: Reply) -> Json {
    match reply {
        Reply::Nil => Json::Null,
        Reply::Int(number) => number.into(),
        Reply::Double(number) => number.into(),
        Reply::Boolean(flag) => flag.into(),
        Reply::BulkString(bytes) | Reply::BigNumber(bytes) => text(&bytes).into(),
        Reply::SimpleString(text) | Reply::VerbatimString { text, .. } => text.into(),
        Reply::Okay => "OK".into(),
        Reply::Array(items) | Reply::Set(items) | Reply::Push { data: items, .. } => {
            items.into_iter().map(json).collect()
        }
        Reply::Map(entries) => Json::Object(
            entries
                .into_iter()
                .map(|(key, value)| (plain(json(key)), json(value)))
                .collect(),
        ),
        Reply::Attribute { data, .. } => json(*data),
        Reply::ServerError(error) => error.to_string().into(),
        _ => Json::Null,
    }
}

/// A JSON string without its quotes; anything else as JSON.
fn plain(json: Json) -> String {
    match json {
        Json::String(text) => text,
        other => other.to_string(),
    }
}

/// What the command `name` answered, one row per item.
fn result_set(name: &str, reply: Reply) -> ResultSet {
    let cell = |reply: Reply| match json(reply) {
        Json::Null => None,
        json => Some(plain(json)),
    };
    let (columns, mut rows): (&[&str], Vec<Vec<Value>>) = match reply {
        Reply::Array(items) if name == "HGETALL" => {
            let mut items = items.into_iter();
            let mut rows = Vec::new();
            while let (Some(field), Some(value)) = (items.next(), items.next()) {
                rows.push(vec![cell(field), cell(value)]);
            }
            (&["field", "value"], rows)
        }
        Reply::Array(items) | Reply::Set(items) => (
            &["result"],
            items.into_iter().map(|item| vec![cell(item)]).collect(),
        ),
        reply if name == "INFO" => (
            &["result"],
            cell(reply)
                .unwrap_or_default()
                .lines()
                .filter(|line| !line.is_empty())
                .map(|line| vec![Some(line.to_string())])
                .collect(),
        ),
        reply => (&["result"], vec![vec![cell(reply)]]),
    };
    let truncated = rows.len() > ROW_LIMIT;
    rows.truncate(ROW_LIMIT);
    let mut result = ResultSet {
        columns: columns
            .iter()
            .map(|name| Column {
                name: (*name).to_string(),
                type_name: String::new(),
                numeric: false,
            })
            .collect(),
        rows,
        truncated,
    };
    mark_numeric(&mut result);
    result
}

#[derive(Debug, PartialEq)]
struct Command {
    text: String,
    /// Where it starts in the text it was parsed from.
    at: usize,
    args: Vec<Vec<u8>>,
}

impl Command {
    fn name(&self) -> String {
        String::from_utf8_lossy(&self.args[0]).to_ascii_uppercase()
    }

    fn reads(&self) -> bool {
        READS.contains(&self.name().as_str())
    }
}

/// Whether `text` holds a command that may change data. Text that does not
/// parse counts, since this only decides whether to ask first.
pub fn writes(text: &str) -> bool {
    parse(text).map_or(true, |commands| {
        commands.iter().any(|command| !command.reads())
    })
}

/// The first line that is not a command, and its byte offset.
pub fn check(text: &str) -> Option<(String, usize)> {
    parse(text).err()
}

/// One command per line; blank lines and lines that start with `#` are not.
fn parse(text: &str) -> Result<Vec<Command>, (String, usize)> {
    let mut commands = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let at = start + (line.len() - line.trim_start().len());
        start += line.len();
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let args = split_args(line)
            .ok_or_else(|| ("a quote is not closed, or text follows it".to_string(), at))?;
        commands.push(Command {
            text: line.to_string(),
            at,
            args,
        });
    }
    Ok(commands)
}

/// Splits a line into arguments the way redis-cli does: `"..."` takes the
/// escapes `\n \r \t \b \a \xHH`, `'...'` only `\'`. `None` when a quote is
/// left open or is followed by more text.
fn split_args(line: &str) -> Option<Vec<Vec<u8>>> {
    let bytes = line.as_bytes();
    let mut args = Vec::new();
    let mut at = 0;
    loop {
        while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        if at == bytes.len() {
            return Some(args);
        }
        let mut arg = Vec::new();
        while let Some(&byte) = bytes.get(at) {
            if byte.is_ascii_whitespace() {
                break;
            }
            at += 1;
            if byte != b'"' && byte != b'\'' {
                arg.push(byte);
                continue;
            }
            loop {
                let inside = *bytes.get(at)?;
                at += 1;
                if inside == byte {
                    break;
                }
                if inside != b'\\' {
                    arg.push(inside);
                    continue;
                }
                let escaped = *bytes.get(at)?;
                if byte == b'\'' {
                    if escaped == b'\'' {
                        at += 1;
                        arg.push(b'\'');
                    } else {
                        arg.push(b'\\');
                    }
                    continue;
                }
                at += 1;
                let hex = (escaped == b'x')
                    .then(|| line.get(at..at + 2))
                    .flatten()
                    .filter(|digits| digits.bytes().all(|digit| digit.is_ascii_hexdigit()))
                    .and_then(|digits| u8::from_str_radix(digits, 16).ok());
                if let Some(value) = hex {
                    at += 2;
                    arg.push(value);
                    continue;
                }
                arg.push(match escaped {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'b' => 0x08,
                    b'a' => 0x07,
                    other => other,
                });
            }
            if bytes
                .get(at)
                .is_some_and(|next| !next.is_ascii_whitespace())
            {
                return None;
            }
        }
        args.push(arg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Option<Vec<String>> {
        let args = split_args(line)?;
        Some(args.iter().map(|arg| text(arg)).collect())
    }

    #[test]
    fn splits_arguments_like_redis_cli() {
        let split = |line: &str| args(line).expect(line);
        assert_eq!(split("SET a  b"), ["SET", "a", "b"]);
        assert_eq!(
            split(r#"SET "a b" '{"n": 1}'"#),
            ["SET", "a b", r#"{"n": 1}"#]
        );
        assert_eq!(split(r#"SET k "a\n\"\x41""#), ["SET", "k", "a\n\"A"]);
        assert_eq!(split(r"SET k 'it\'s \n'"), ["SET", "k", r"it's \n"]);
        assert_eq!(split(r#"SET k """#), ["SET", "k", ""]);
        assert_eq!(split("SET 鍵 值"), ["SET", "鍵", "值"]);
        assert_eq!(args(r#"SET k "open"#), None);
        assert_eq!(args(r#"SET k "a"b"#), None);
        assert_eq!(args(r#"SET k "a\"#), None);
    }

    #[test]
    fn binary_text_can_be_pasted_back() {
        let key = b"a\xff\"\\\n";
        let shown = text(key);
        assert_eq!(shown, r#""a\xff\"\\\x0a""#);
        assert_eq!(split_args(&shown), Some(vec![key.to_vec()]));
    }

    #[test]
    fn finds_commands_and_the_line_that_breaks() {
        let commands = parse("# note\n\n  GET a\r\nget b").expect("commands");
        let found: Vec<(&str, usize)> = commands
            .iter()
            .map(|command| (command.text.as_str(), command.at))
            .collect();
        assert_eq!(found, [("GET a", 10), ("get b", 17)]);
        assert_eq!(check("GET a\nGET 'b").map(|(_, at)| at), Some(6));
    }

    #[test]
    fn only_known_reads_count_as_reading() {
        assert!(!writes("get a\nHGETALL b\n# DEL c"));
        for command in [
            "SET a 1",
            "flushall",
            "GETDEL a",
            "GETEX a EX 1",
            "EVAL 'return 1' 0",
            "SORT a STORE b",
            "CONFIG GET requirepass",
            "GET 'open",
        ] {
            assert!(writes(command), "{command}");
        }
    }

    /// Needs a server, as the Redis test in `db::tests` does. Uses database 5.
    #[tokio::test]
    async fn redis_drops_a_write_when_a_watched_key_changes() {
        let Ok(url) = std::env::var("NOVERDBEE_TEST_REDIS_URL") else {
            eprintln!("skipped: NOVERDBEE_TEST_REDIS_URL is not set");
            return;
        };
        let record = crate::db::tests::url_record(crate::db::DRIVER_REDIS, &url);
        let session = RedisSession::open(&record).await.expect("connect");
        let (_, mut writer) = session.writer("db5").await.expect("writer");
        let (_, mut other) = session.writer("db5").await.expect("other");
        let run = |text: &'static str| {
            let mut command = Cmd::new();
            text.split(' ').for_each(|word| {
                command.arg(word);
            });
            command
        };
        let watch = run("WATCH race").query_async::<()>(&mut writer).await;
        watch.expect("watch");
        let set = run("SET race theirs").query_async::<()>(&mut other).await;
        set.expect("set");
        let mut pipe = redis::pipe();
        pipe.atomic().cmd("SET").arg("race").arg("ours");
        let error = session.commit(&pipe, &mut writer).await.unwrap_err();
        assert!(error.contains("nothing was written"), "{error}");
        let kept = run("GETDEL race").query_async::<String>(&mut other).await;
        assert_eq!(kept.expect("get"), "theirs");
    }

    #[test]
    fn previews_say_when_they_are_cut() {
        let string = |bytes: &[u8], size| {
            preview("string", Reply::BulkString(bytes.to_vec()), Some(size)).expect("text")
        };
        assert_eq!(string("值".as_bytes(), 3), "值");
        // The last character is cut in half.
        assert_eq!(string(&"值值".as_bytes()[..5], 6), "值…");

        let bulk = |text: &str| Reply::BulkString(text.as_bytes().to_vec());
        let hash = Reply::Array(vec![
            bulk("0"),
            Reply::Array(vec![bulk("name"), bulk("ann")]),
        ]);
        assert_eq!(
            preview("hash", hash, Some(1)).as_deref(),
            Some(r#"{"name":"ann"}"#)
        );
    }
}
