//! Guarded commits: every entity write as one all-or-nothing step, with no
//! graph-wide write lock.
//!
//! A write reads what it needs without any lock, computes its changes in
//! Rust, and sends them to Redis as one [`Commit`]: a list of *guards* (the
//! state the changes were computed from) and a list of *changes*. One Lua
//! script checks every guard first and applies every change only when all of
//! them still hold. Lua runs without interleaving on its slot, and every key
//! of a commit carries the graph's `{g}` hash tag, so the commit is atomic in
//! standalone and cluster mode alike.
//!
//! When a guard no longer holds, another writer changed that state between
//! the read and the commit. Nothing is applied, and [`commit_with_retry`]
//! reads again and computes a fresh commit. Writers on one graph therefore
//! never wait for one another and are not refused because someone else was
//! writing; two writers that change the same entity simply take turns.
//!
//! Every change is checked (command and arity) before the first one is
//! applied, so a malformed commit fails without writing anything.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::time::{Duration, Instant};

use redis::ConnectionLike;

use cypher_core::error::StorageError;

use crate::connection::RedisConn;
use crate::error_metrics::{
    REDIS_WRITE_COMMIT_CONFLICTS_TOTAL, REDIS_WRITE_COMMIT_EXHAUSTED_TOTAL,
};

/// Most members or fields sent in one change, so `unpack` stays well inside
/// the Lua stack limit.
const MAX_ARGS_PER_CHANGE: usize = 1000;

/// How long a write keeps retrying a commit whose guards keep failing.
const RETRY_BUDGET: Duration = Duration::from_secs(30);

/// Checks every guard, then applies every change, in one step.
///
/// `ARGV` holds the guard count, the guards, the change count and the
/// changes. Each guard and change names its key by its position in `KEYS`.
///
/// Guards:
/// * `F <key> <field> 1 <value>`: `HGET key field` equals `value`;
///   `F <key> <field> 0 -`: the field (or the whole hash) is absent.
/// * `V <key> 1 <value>`: `GET key` equals `value`; `V <key> 0 -`: the key is
///   absent.
/// * `E <key> 1|0`: the key exists, or does not.
/// * `S <key> <n> <member>...`: the set holds exactly these `n` members.
///
/// Changes: `HSET|SADD|SREM <key> <n> <arg>...`, `DEL <key> 0`,
/// `INCR <key> 0` and `FLOOR <key> 1 <value>` (raise a counter to at least
/// `value`). `FLOOR` compares the decimal text exactly, because Lua numbers
/// are doubles and cannot tell 2^53 from 2^53 + 1.
///
/// Returns `0` when the commit was applied, or the 1-based position of the
/// first guard that no longer holds.
pub(crate) const GUARDED_COMMIT_SCRIPT: &str = r#"
local pos = 1
local function take()
    local value = ARGV[pos]
    pos = pos + 1
    return value
end

local guards = tonumber(take())
for i = 1, guards do
    local kind = take()
    local key = KEYS[tonumber(take())]
    if kind == "F" then
        local field = take()
        local present = take()
        local value = take()
        local current = redis.call("HGET", key, field)
        if present == "1" then
            if current ~= value then
                return i
            end
        elseif current then
            return i
        end
    elseif kind == "V" then
        local present = take()
        local value = take()
        local current = redis.call("GET", key)
        if present == "1" then
            if current ~= value then
                return i
            end
        elseif current then
            return i
        end
    elseif kind == "E" then
        if redis.call("EXISTS", key) ~= tonumber(take()) then
            return i
        end
    elseif kind == "S" then
        local count = tonumber(take())
        if redis.call("SCARD", key) ~= count then
            return i
        end
        for _ = 1, count do
            if redis.call("SISMEMBER", key, take()) == 0 then
                return i
            end
        end
    else
        return redis.error_reply("BAD_COMMIT guard " .. tostring(kind))
    end
end

local plan = {}
local changes = tonumber(take())
for i = 1, changes do
    local command = take()
    local key = KEYS[tonumber(take())]
    local count = tonumber(take())
    local args = {}
    for j = 1, count do
        args[j] = take()
    end
    local valid = key ~= nil
        and (((command == "HSET") and count >= 2 and count % 2 == 0)
            or ((command == "SADD" or command == "SREM") and count >= 1)
            or ((command == "DEL" or command == "INCR") and count == 0)
            or (command == "FLOOR" and count == 1
                and (args[1] == "0" or string.match(args[1], "^[1-9]%d*$"))))
    if not valid then
        return redis.error_reply("BAD_COMMIT change " .. tostring(command))
    end
    plan[i] = { command, key, args }
end

for i = 1, changes do
    local command, key, args = plan[i][1], plan[i][2], plan[i][3]
    if command == "DEL" or command == "INCR" then
        redis.call(command, key)
    elseif command == "FLOOR" then
        -- Counters hold canonical decimals (no sign, no leading zero), so the
        -- longer text is the larger number and equal lengths compare as text.
        local current = redis.call("GET", key) or "0"
        local floor = args[1]
        if #current < #floor or (#current == #floor and current < floor) then
            redis.call("SET", key, floor)
        end
    else
        redis.call(command, key, unpack(args))
    end
end
return 0
"#;

fn guarded_commit_script() -> &'static redis::Script {
    static SCRIPT: std::sync::OnceLock<redis::Script> = std::sync::OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(GUARDED_COMMIT_SCRIPT))
}

/// Adds `ARGV[1]` to counter `KEYS[1]` and returns the new value, but only
/// while the graph is still the one the caller checked: its `_deleting`
/// marker `KEYS[2]` is absent and its fence counter `KEYS[3]` still holds
/// `ARGV[3]` (`ARGV[2]` is `1`) or is still absent (`ARGV[2]` is `0`).
/// Returns nil otherwise, and changes nothing.
const GUARDED_INCRBY_SCRIPT: &str = r#"
if redis.call("EXISTS", KEYS[2]) == 1 then
    return false
end
local fence = redis.call("GET", KEYS[3])
if ARGV[2] == "1" then
    if fence ~= ARGV[3] then
        return false
    end
elseif fence then
    return false
end
return redis.call("INCRBY", KEYS[1], ARGV[1])
"#;

fn guarded_incrby_script() -> &'static redis::Script {
    static SCRIPT: std::sync::OnceLock<redis::Script> = std::sync::OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(GUARDED_INCRBY_SCRIPT))
}

/// Adds `by` to `counter` while `deleting` is absent and `fence_key` still
/// holds `fence`; see [`GUARDED_INCRBY_SCRIPT`]. Returns the new value, or
/// `None` when the guard failed and nothing changed.
pub(crate) fn guarded_incrby(
    conn: &mut dyn ConnectionLike,
    counter: &str,
    deleting: &str,
    fence_key: &str,
    fence: Option<&str>,
    by: i64,
) -> Result<Option<i64>, StorageError> {
    guarded_incrby_script()
        .key(counter)
        .key(deleting)
        .key(fence_key)
        .arg(by)
        .arg(if fence.is_some() { "1" } else { "0" })
        .arg(fence.unwrap_or("-"))
        .invoke(conn)
        .map_err(crate::backend_storage_error)
}

/// The guards and changes of one write. See the module text.
#[derive(Debug, Default)]
pub(crate) struct Commit {
    keys: Vec<String>,
    positions: HashMap<String, usize>,
    guards: Vec<String>,
    guard_count: usize,
    changes: Vec<String>,
    change_count: usize,
}

/// What a write decided after reading.
pub(crate) enum Plan<T> {
    /// Send this commit; return the value once it is applied.
    Commit(Commit, T),
    /// Nothing needs writing: return the value now.
    Done(T),
}

/// Whether a commit was applied.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Applied,
    /// A guard no longer held: nothing was written.
    Conflict,
}

impl Commit {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The 1-based position of `key` in `KEYS`, adding it on first use.
    fn key(&mut self, key: &str) -> String {
        if let Some(position) = self.positions.get(key) {
            return position.to_string();
        }
        self.keys.push(key.to_string());
        let position = self.keys.len();
        self.positions.insert(key.to_string(), position);
        position.to_string()
    }

    /// Guard: field `field` of hash `key` is `value`, or absent for `None`.
    pub(crate) fn field_is(&mut self, key: &str, field: &str, value: Option<&str>) {
        let position = self.key(key);
        self.guards.extend([
            "F".to_string(),
            position,
            field.to_string(),
            if value.is_some() { "1" } else { "0" }.to_string(),
            value.unwrap_or("-").to_string(),
        ]);
        self.guard_count += 1;
    }

    /// Guard: string `key` holds `value`, or is absent for `None`.
    pub(crate) fn value_is(&mut self, key: &str, value: Option<&str>) {
        let position = self.key(key);
        self.guards.extend([
            "V".to_string(),
            position,
            if value.is_some() { "1" } else { "0" }.to_string(),
            value.unwrap_or("-").to_string(),
        ]);
        self.guard_count += 1;
    }

    /// Guard: `key` exists (`true`) or does not (`false`).
    pub(crate) fn exists(&mut self, key: &str, exists: bool) {
        let position = self.key(key);
        self.guards.extend([
            "E".to_string(),
            position,
            if exists { "1" } else { "0" }.to_string(),
        ]);
        self.guard_count += 1;
    }

    /// Guard: set `key` holds exactly `members` (an empty slice: the set is
    /// empty or absent).
    pub(crate) fn set_is<S: AsRef<str>>(&mut self, key: &str, members: &[S]) {
        let position = self.key(key);
        self.guards.push("S".to_string());
        self.guards.push(position);
        self.guards.push(members.len().to_string());
        self.guards
            .extend(members.iter().map(|member| member.as_ref().to_string()));
        self.guard_count += 1;
    }

    fn change(&mut self, command: &str, key: &str, args: Vec<String>) {
        let position = self.key(key);
        self.changes.push(command.to_string());
        self.changes.push(position);
        self.changes.push(args.len().to_string());
        self.changes.extend(args);
        self.change_count += 1;
    }

    /// Sets fields of hash `key`.
    pub(crate) fn hset(&mut self, key: &str, pairs: &[(&str, &str)]) {
        for chunk in pairs.chunks(MAX_ARGS_PER_CHANGE / 2) {
            let args = chunk
                .iter()
                .flat_map(|(field, value)| [field.to_string(), value.to_string()])
                .collect();
            self.change("HSET", key, args);
        }
    }

    fn members(&mut self, command: &str, key: &str, members: Vec<String>) {
        for chunk in members.chunks(MAX_ARGS_PER_CHANGE) {
            self.change(command, key, chunk.to_vec());
        }
    }

    /// Adds members to set `key`.
    pub(crate) fn sadd<I, S>(&mut self, key: &str, members: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let members = members.into_iter().map(Into::into).collect();
        self.members("SADD", key, members);
    }

    /// Removes members from set `key`.
    pub(crate) fn srem<I, S>(&mut self, key: &str, members: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let members = members.into_iter().map(Into::into).collect();
        self.members("SREM", key, members);
    }

    /// Deletes `key`.
    pub(crate) fn del(&mut self, key: &str) {
        self.change("DEL", key, Vec::new());
    }

    /// Adds one to counter `key`.
    pub(crate) fn incr(&mut self, key: &str) {
        self.change("INCR", key, Vec::new());
    }

    /// Raises counter `key` to at least `value`.
    pub(crate) fn raise_floor(&mut self, key: &str, value: u64) {
        self.change("FLOOR", key, vec![value.to_string()]);
    }

    /// True when the commit changes nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.change_count == 0
    }

    /// The keys the commit reads or writes, in `KEYS` order.
    #[cfg(test)]
    pub(crate) fn keys(&self) -> &[String] {
        &self.keys
    }

    /// The script's `ARGV`.
    pub(crate) fn args(&self) -> Vec<String> {
        let mut args = Vec::with_capacity(self.guards.len() + self.changes.len() + 2);
        args.push(self.guard_count.to_string());
        args.extend(self.guards.iter().cloned());
        args.push(self.change_count.to_string());
        args.extend(self.changes.iter().cloned());
        args
    }
}

/// Sends one commit. An empty commit is applied without a round trip.
pub(crate) fn run_commit(
    conn: &mut dyn ConnectionLike,
    commit: &Commit,
) -> Result<Outcome, StorageError> {
    if commit.is_empty() {
        return Ok(Outcome::Applied);
    }
    let mut invocation = guarded_commit_script().prepare_invoke();
    for key in &commit.keys {
        invocation.key(key.as_str());
    }
    for arg in commit.args() {
        invocation.arg(arg);
    }
    let failed_guard: i64 = invocation
        .invoke(conn)
        .map_err(crate::backend_storage_error)?;
    Ok(if failed_guard == 0 {
        Outcome::Applied
    } else {
        Outcome::Conflict
    })
}

/// A pause of up to `2^attempt` ms (at most 20 ms), drawn at random so
/// writers that met on one entity do not meet again.
fn backoff(attempt: u32) -> Duration {
    let ceiling = 1u64 << attempt.min(5);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(attempt);
    let micros = hasher.finish() % (ceiling.min(20) * 1000);
    Duration::from_micros(micros)
}

/// Runs `step` until it returns a value. `None` means a guard failed and
/// nothing was written; the step is then tried again after a short random
/// pause, for at most [`RETRY_BUDGET`], after which the write fails with
/// `TransactionConflict`.
pub(crate) fn retry_on_conflict<T, F>(mut step: F) -> Result<T, StorageError>
where
    F: FnMut() -> Result<Option<T>, StorageError>,
{
    let started = Instant::now();
    let mut attempt: u32 = 0;
    loop {
        if let Some(value) = step()? {
            return Ok(value);
        }
        metrics::counter!(REDIS_WRITE_COMMIT_CONFLICTS_TOTAL).increment(1);
        if started.elapsed() >= RETRY_BUDGET {
            metrics::counter!(REDIS_WRITE_COMMIT_EXHAUSTED_TOTAL).increment(1);
            tracing::warn!(
                attempts = attempt + 1,
                "write gave up: the state it read kept changing for {RETRY_BUDGET:?}"
            );
            return Err(StorageError::TransactionConflict);
        }
        if attempt > 0 {
            std::thread::sleep(backoff(attempt));
        }
        attempt = attempt.saturating_add(1);
    }
}

/// Runs `plan` and sends its commit, again and again while the commit's
/// guards fail, until it is applied or `plan` decides there is nothing to
/// write. `plan` reads the store afresh on every call, and must return an
/// error rather than the same commit when what it reads shows the write can
/// no longer succeed (a node or the graph is gone, an ID is taken).
pub(crate) fn commit_with_retry<T, F>(conn: &mut RedisConn, mut plan: F) -> Result<T, StorageError>
where
    F: FnMut(&mut RedisConn) -> Result<Plan<T>, StorageError>,
{
    retry_on_conflict(|| match plan(conn)? {
        Plan::Done(value) => Ok(Some(value)),
        Plan::Commit(commit, value) => Ok(match run_commit(conn.as_mut(), &commit)? {
            Outcome::Applied => Some(value),
            Outcome::Conflict => None,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_numbered_once_in_first_use_order() {
        let mut commit = Commit::new();
        commit.exists("G:{g}:_deleting", false);
        commit.sadd("G:{g}:nodes", ["1"]);
        commit.sadd("G:{g}:nodes", ["2"]);
        commit.field_is("G:{g}:node:1", "props", Some("{}"));
        assert_eq!(
            commit.keys(),
            ["G:{g}:_deleting", "G:{g}:nodes", "G:{g}:node:1"]
        );
    }

    #[test]
    fn value_guards_and_increments_are_encoded() {
        let mut commit = Commit::new();
        commit.value_is("G:{g}:write_lock_fence", Some("7"));
        commit.value_is("G:{g}:other", None);
        commit.del("G:{g}:_deleting");
        commit.incr("G:{g}:write_lock_fence");
        assert_eq!(
            commit.args(),
            [
                "2", "V", "1", "1", "7", "V", "2", "0", "-", "2", "DEL", "3", "0", "INCR", "1",
                "0",
            ]
        );
    }

    #[test]
    fn args_hold_the_guards_then_the_changes() {
        let mut commit = Commit::new();
        commit.exists("k1", false);
        commit.field_is("k2", "props", None);
        commit.set_is("k3", &["a", "b"]);
        commit.hset("k2", &[("labels", "[]"), ("props", "{}")]);
        commit.srem("k3", ["a"]);
        commit.del("k1");
        commit.raise_floor("k4", 7);
        assert_eq!(
            commit.args(),
            [
                "3", "E", "1", "0", "F", "2", "props", "0", "-", "S", "3", "2", "a", "b", "4",
                "HSET", "2", "4", "labels", "[]", "props", "{}", "SREM", "3", "1", "a", "DEL", "1",
                "0", "FLOOR", "4", "1", "7",
            ]
        );
    }

    #[test]
    fn long_member_lists_are_split_into_bounded_changes() {
        let mut commit = Commit::new();
        commit.sadd("k", (0..2500).map(|i| i.to_string()));
        let args = commit.args();
        assert_eq!(args[1], "3", "three changes for 2500 members");
        assert_eq!(args[4], "1000");
    }

    #[test]
    fn an_empty_commit_is_applied_without_a_round_trip() {
        struct NoCalls;
        impl ConnectionLike for NoCalls {
            fn req_packed_command(&mut self, _: &[u8]) -> redis::RedisResult<redis::Value> {
                panic!("no round trip expected")
            }
            fn req_packed_commands(
                &mut self,
                _: &[u8],
                _: usize,
                _: usize,
            ) -> redis::RedisResult<Vec<redis::Value>> {
                panic!("no round trip expected")
            }
            fn get_db(&self) -> i64 {
                0
            }
            fn check_connection(&mut self) -> bool {
                true
            }
            fn is_open(&self) -> bool {
                true
            }
        }
        let mut commit = Commit::new();
        commit.exists("k", false);
        assert_eq!(run_commit(&mut NoCalls, &commit).unwrap(), Outcome::Applied);
    }

    #[test]
    fn backoff_stays_within_twenty_milliseconds() {
        for attempt in 0..40 {
            assert!(backoff(attempt) < Duration::from_millis(20));
        }
    }
}
