//! Rally's own way to Marshal's daemon (RAL-199): a Myko client of the daemon itself, so nothing
//! waits on a shim subcommand. Upstream Marshal 0.60.2's `marshal-shim` has no `roster`, and
//! Muster's daemon is retired, so `<shim> roster` can no longer give the roster.
//!
//! Reading the roster publishes nothing, so it puts no row on it. The rows are shaped the way the
//! viewer and [`crate::shims`] read a shim's roster: what the session said about itself is
//! `declared`, and what the daemon holds about its connection and wait is `recorded`.
//!
//! Sending ([`send`], RAL-199 part 2) needs a sender on the roster, since the daemon names the
//! sender from the connection's session. So Rally registers its own: kind `service`, project
//! `rally`, a stable id per machine and command (`rally-digest@Murph`), only for as long as the
//! send takes, and deletes it after. It never sends as an agent's session. A `service` row is
//! never shown as a team or counted as one: [`shape`] leaves it out and counts it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use marshal_entities::{
    BroadcastMessage, BroadcastMessageResult, DeleteSession, DeleteSessionResult,
    GetAllRoomMembers, GetAllSessionNicknames, GetAllSessions, GetAllWakeWatchers,
    GetMessageReadsByIds, HostInfo, MessageRead, MessageReadId, RegisterSession, RoomId,
    RoomMember, SendMessage, SendMessageResult, Session, SessionId, SessionNickname, WakeWatcher,
};
use myko::client::MykoClient;
use myko::prelude::Gettable as _;
use serde_json::{Value, json};

use crate::own_marshal::OwnMarshal;

/// The name `RALLY_ROSTER_FROM` gives this source: not a command, but Rally reading Marshal's daemon.
pub const SOURCE: &str = "marshal";

/// Where the daemon is when nothing says otherwise, as `marshal-shim` has it.
pub const DEFAULT_ADDRESS: &str = "ws://localhost:6155";

/// How long a roster read may take before it's given up on, connecting included.
pub const ROSTER_LIMIT: Duration = Duration::from_secs(10);

/// Rally's own override of the daemon's address, which wins over everything `marshal-shim` reads.
/// The tests set it to a port nothing listens on, so no test ever reaches a live daemon.
pub const OVERRIDE_ENV: &str = "RALLY_MARSHAL_ADDRESS";

/// The daemon's address: [`OVERRIDE_ENV`] when it's set, and otherwise found the way
/// `marshal-shim` finds it, first match wins: the first line of `marshal/daemon-address` under
/// `$XDG_CONFIG_HOME` or `~/.config`, then `MARSHAL_DAEMON_ADDRESS`, then `MYKO_ADDRESS`, then
/// [`DEFAULT_ADDRESS`]. The file comes before the variables, as it does for the shim, so Rally and
/// the sessions it reads about agree on the daemon.
pub fn daemon_address() -> String {
    if let Some(address) = std::env::var(OVERRIDE_ENV)
        .ok()
        .filter(|address| !address.trim().is_empty())
    {
        return address.trim().to_owned();
    }
    address_from(
        address_file_candidates()
            .into_iter()
            .find_map(|path| std::fs::read_to_string(path).ok())
            .as_deref(),
        std::env::var("MARSHAL_DAEMON_ADDRESS").ok().as_deref(),
        std::env::var("MYKO_ADDRESS").ok().as_deref(),
    )
}

/// [`daemon_address`] with its inputs given.
pub fn address_from(file: Option<&str>, env: Option<&str>, legacy: Option<&str>) -> String {
    let file = file.and_then(|text| text.lines().next()).map(str::trim);
    [file, env.map(str::trim), legacy.map(str::trim)]
        .into_iter()
        .flatten()
        .find(|address| !address.is_empty())
        .unwrap_or(DEFAULT_ADDRESS)
        .to_owned()
}

fn address_file_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
        out.push(PathBuf::from(xdg).join("marshal").join("daemon-address"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        out.push(PathBuf::from(home).join(".config/marshal/daemon-address"));
    }
    out
}

/// Marshal's roster now, as `{"sessions": [...]}`, read from the daemon at [`daemon_address`]
/// within [`ROSTER_LIMIT`].
pub fn roster() -> Result<Value, String> {
    roster_at(&daemon_address(), ROSTER_LIMIT)
}

/// The roster of the daemon at `address`, within `limit`. `Err` says why there's none: the daemon
/// couldn't be reached, refused a query, or didn't answer every query in time.
pub fn roster_at(address: &str, limit: Duration) -> Result<Value, String> {
    // A refused connection is said at once: the Myko client would retry until the limit.
    let dial = Dial::prepare(address, limit)?;
    marshal_entities::link();
    let client = MykoClient::new_with_auto_reconnect(false);
    // Raw, so the fields `marshal-entities` 0.60.2 doesn't have are read too (RAL-258).
    let sessions = client.watch_query_raw_state(all_sessions_raw());
    let nicknames = client.watch_query_state::<GetAllSessionNicknames>(GetAllSessionNicknames {});
    let members = client.watch_query_state::<GetAllRoomMembers>(GetAllRoomMembers {});
    let watchers = client.watch_query_state::<GetAllWakeWatchers>(GetAllWakeWatchers {});
    dial.apply(&client);
    let until = Instant::now() + limit;
    let result = loop {
        let errors: Vec<String> = [
            sessions.error().get(),
            nicknames.error().get(),
            members.error().get(),
            watchers.error().get(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !errors.is_empty() {
            break Err(format!(
                "the daemon at {address} refused a query: {}",
                errors.join("; ")
            ));
        }
        let ready = sessions.ready().get()
            && nicknames.ready().get()
            && members.ready().get()
            && watchers.ready().get();
        if ready {
            let (rows, limits) = decode_sessions(&sessions.items().get());
            break Ok(shape_with(
                &rows,
                &limits,
                &nicknames.items().get(),
                &members.items().get(),
                &watchers.items().get(),
                now_ms(),
            ));
        }
        if Instant::now() >= until {
            break Err(dial.explain(format!(
                "no roster from the daemon at {address} within {}s: it's unreachable or didn't answer",
                limit.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    client.close();
    result
}

/// A session parked on its usage limit (Marshal's MAR-165): when its last turn ended on the limit,
/// and when the limit resets, if Marshal could tell. Read from the session row's own JSON, since
/// `marshal-entities` 0.60.2, which Rally decodes the roster with, doesn't have these fields; a
/// daemon from before MAR-165 has none, and nothing reads limited (RAL-258).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsageLimit {
    pub since_ms: i64,
    pub until_ms: Option<i64>,
}

impl UsageLimit {
    /// The limit on one raw session row: its `usageLimitedAt`, and `usageLimitedUntil` beside it.
    pub fn of(row: &Value) -> Option<Self> {
        Some(Self {
            since_ms: row.get("usageLimitedAt")?.as_i64()?,
            until_ms: row.get("usageLimitedUntil").and_then(Value::as_i64),
        })
    }
}

/// `GetAllSessions` as a raw query, so its rows come as JSON (RAL-258).
fn all_sessions_raw() -> myko::wire::WrappedQuery {
    use myko::prelude::{QueryId as _, QueryItemType as _};
    let query = GetAllSessions {};
    myko::wire::WrappedQuery {
        query: serde_json::to_value(&query).unwrap_or_else(|_| json!({})),
        query_id: query.query_id(),
        query_item_type: GetAllSessions::query_item_type_static(),
        window: None,
    }
}

/// Raw session rows as `marshal-entities` sessions, with the usage limits they carry by session
/// id. A row that won't decode is left out, as the typed query would have.
pub fn decode_sessions(raw: &[Value]) -> (Vec<Arc<Session>>, HashMap<String, UsageLimit>) {
    let mut sessions = Vec::new();
    let mut limits = HashMap::new();
    for row in raw {
        let Ok(session) = serde_json::from_value::<Session>(row.clone()) else {
            continue;
        };
        if let Some(limit) = UsageLimit::of(row) {
            limits.insert(session.id.0.to_string(), limit);
        }
        sessions.push(Arc::new(session));
    }
    (sessions, limits)
}

/// The `kind` Rally's own sessions declare, so no reader takes one for a team.
pub const SERVICE_KIND: &str = "service";

/// How long a send may take, connecting, registering and the daemon's answer included.
pub const SEND_LIMIT: Duration = Duration::from_secs(15);

/// What came of a [`send`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    /// The daemon stored it: its message id and the session it went to.
    Delivered {
        message_id: String,
        to_session_id: String,
    },
    /// Nothing was sent, since the recipient isn't on this daemon's roster or the daemon couldn't
    /// be reached. Another source may be tried.
    NotHere(String),
    /// It failed after it may have been delivered, or the daemon refused it: try nothing else.
    Failed(String),
}

/// The id Rally's own session has for `command` on this machine, as `rally-digest@Murph`: stable,
/// so each run replaces its own row rather than adding one.
pub fn service_id(command: &str) -> String {
    format!("rally-{command}@{}", machine())
}

fn machine() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// Sends `body` to `to`, a session id or a nickname on the roster, from Rally's own `command`
/// session, through the daemon at [`daemon_address`].
pub fn send(command: &str, to: &str, body: &str) -> Sent {
    send_from(&daemon_address(), command, to, body)
}

/// [`send`], through the daemon at `address`.
pub fn send_from(address: &str, command: &str, to: &str, body: &str) -> Sent {
    send_through(OwnMarshal::from_env().as_ref(), address, command, to, body)
}

/// [`send`], through Rally's `own` Marshal.
pub fn send_by(own: &OwnMarshal, command: &str, to: &str, body: &str) -> Sent {
    match own.address() {
        Ok(address) => send_through(Some(own), &address, command, to, body),
        Err(why) => Sent::NotHere(why),
    }
}

fn send_through(
    own: Option<&OwnMarshal>,
    address: &str,
    command: &str,
    to: &str,
    body: &str,
) -> Sent {
    let state_dir = std::env::var_os("RALLY_STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state/rally"))
        })
        .unwrap_or_else(|| PathBuf::from("/"));
    let dial = Dial::prepare_with(own, address, SEND_LIMIT);
    send_on(
        dial,
        address,
        &service_id(command),
        &state_dir.to_string_lossy(),
        to,
        body,
        SEND_LIMIT,
    )
}

/// Whether session `to` hasn't read `message` yet, by Rally's `own` Marshal.
pub fn unread(own: &OwnMarshal, message: &str, to: &str, limit: Duration) -> Result<bool, String> {
    let address = &own.address()?;
    let dial = Dial::prepare_with(Some(own), address, limit)?;
    marshal_entities::link();
    let until = Instant::now() + limit;
    let client = MykoClient::new_with_auto_reconnect(false);
    let ids = vec![MessageReadId(Arc::from(MessageRead::make_id(message, to)))];
    let reads = client.watch_query_state::<GetMessageReadsByIds>(GetMessageReadsByIds { ids });
    dial.apply(&client);
    let read = wait(until, || {
        if let Some(error) = reads.error().get() {
            return Some(Err(format!(
                "the daemon at {address} refused a query: {error}"
            )));
        }
        reads
            .ready()
            .get()
            .then(|| Ok(!reads.items().get().is_empty()))
    })
    .unwrap_or_else(|| {
        Err(dial.explain(format!(
            "no answer from the daemon at {address} within {}s",
            limit.as_secs()
        )))
    });
    client.close();
    read.map(|read| !read)
}

/// [`send`] to the daemon at `address`, as the session `id` started in `cwd`, within `limit`.
pub fn send_at(address: &str, id: &str, cwd: &str, to: &str, body: &str, limit: Duration) -> Sent {
    let dial = Dial::prepare(address, limit);
    send_on(dial, address, id, cwd, to, body, limit)
}

fn send_on(
    dial: Result<Dial, String>,
    address: &str,
    id: &str,
    cwd: &str,
    to: &str,
    body: &str,
    limit: Duration,
) -> Sent {
    let dial = match dial {
        Ok(dial) => dial,
        Err(why) => return Sent::NotHere(why),
    };
    marshal_entities::link();
    let until = Instant::now() + limit;
    let client = MykoClient::new_with_auto_reconnect(false);
    // Raw, for each session's usage limit beside the 0.60.2 decode (RAL-258).
    let sessions = client.watch_query_raw_state(all_sessions_raw());
    let nicknames = client.watch_query_state::<GetAllSessionNicknames>(GetAllSessionNicknames {});
    let watchers = client.watch_query_state::<GetAllWakeWatchers>(GetAllWakeWatchers {});
    dial.apply(&client);
    let sent = (|| {
        wait(until, || {
            if let Some(error) = sessions
                .error()
                .get()
                .or_else(|| nicknames.error().get())
                .or_else(|| watchers.error().get())
            {
                return Some(Err(Sent::NotHere(format!(
                    "the daemon at {address} refused a query: {error}"
                ))));
            }
            (sessions.ready().get() && nicknames.ready().get() && watchers.ready().get())
                .then_some(Ok(()))
        })
        .unwrap_or_else(|| {
            Err(Sent::NotHere(dial.explain(format!(
                "no roster from the daemon at {address} within {}s",
                limit.as_secs()
            ))))
        })?;
        let (rows, limits) = decode_sessions(&sessions.items().get());
        let to_session_id = match recipient_with(
            &rows,
            &limits,
            &nicknames.items().get(),
            &watchers.items().get(),
            now_ms(),
            to,
        ) {
            Ok(id) => id,
            Err(why) => return Err(Sent::NotHere(why)),
        };
        let me = register_service(
            &client,
            &|| decode_sessions(&sessions.items().get()).0,
            id,
            cwd,
            "sending",
            until,
            limit,
        )
        .map_err(Sent::NotHere)?;
        let result = client.send_command::<SendMessage, SendMessageResult>(&SendMessage {
            to_session_id: to_session_id.clone(),
            response_required: false,
            body: body.to_owned(),
            as_session: None,
        });
        // From here it may have been delivered, so nothing else is tried.
        let sent = wait(until, || match result.get() {
            Some(Ok(result)) => Some(Sent::Delivered {
                message_id: result.message_id.0.to_string(),
                to_session_id: result.to_session_id.0.to_string(),
            }),
            Some(Err(error)) => Some(Sent::Failed(format!(
                "the daemon refused the message: {error}"
            ))),
            None => None,
        })
        .unwrap_or_else(|| {
            Sent::Failed(format!(
                "no answer to the message within {}s: it may have been delivered",
                limit.as_secs()
            ))
        });
        unregister_service(&client, me);
        Ok(sent)
    })();
    client.close();
    match sent {
        Ok(sent) | Err(sent) => sent,
    }
}

/// Registers Rally's own session `id` (kind `service`, project `rally`) on `client`'s connection,
/// and waits until the daemon has bound it there, since the daemon names a sender, or a room
/// command's caller, by that binding. `doing` finishes its task line, "Rally's digest sending".
fn register_service(
    client: &MykoClient,
    sessions: &dyn Fn() -> Vec<Arc<Session>>,
    id: &str,
    cwd: &str,
    doing: &str,
    until: Instant,
    limit: Duration,
) -> Result<SessionId, String> {
    let me = SessionId(Arc::from(id));
    let now = now_ms();
    let session = Session {
        id: me.clone(),
        client_id: None,
        agent_id: None,
        pid: std::process::id(),
        cwd: cwd.to_owned(),
        git_branch: None,
        current_task: Some(format!(
            "Rally's {} {doing}",
            id.trim_start_matches("rally-")
        )),
        session_name: None,
        activity: Some("busy".to_owned()),
        kind: Some(SERVICE_KIND.to_owned()),
        connected_at: now,
        last_activity_at: Some(now),
        last_tool: None,
        last_tool_at: None,
        operator: std::env::var("USER").ok(),
        host: Some(HostInfo {
            name: machine(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
        }),
        project: Some("rally".to_owned()),
        channels_enabled: None,
        acks_pushes: None,
    };
    let registered = client.send_command::<RegisterSession, ()>(&RegisterSession { session });
    wait(until, || match registered.get() {
        Some(Err(error)) => Some(Err(format!("the daemon refused Rally's session: {error}"))),
        Some(Ok(())) => sessions()
            .iter()
            .any(|s| s.id == me && s.client_id.is_some())
            .then_some(Ok(())),
        None => None,
    })
    .unwrap_or_else(|| {
        Err(format!(
            "the daemon didn't register Rally's session within {}s",
            limit.as_secs()
        ))
    })?;
    Ok(me)
}

/// Deletes Rally's own session `me`, waiting a moment for the daemon's answer.
fn unregister_service(client: &MykoClient, me: SessionId) {
    let deleted =
        client.send_command::<DeleteSession, DeleteSessionResult>(&DeleteSession { id: me });
    let _ = wait(Instant::now() + Duration::from_secs(2), || {
        deleted.get().map(|_| ())
    });
}

/// How long one room operation may take, connecting, registering and the daemon's answer included.
pub const ROOM_LIMIT: Duration = Duration::from_secs(15);

/// A rally's room on the daemon at `address` (RAL-233), worked by Rally's own `rally-rooms`
/// session, registered only for as long as each operation takes.
pub struct DaemonRooms {
    pub address: String,
    pub id: String,
    pub cwd: String,
    pub limit: Duration,
}

impl DaemonRooms {
    /// The daemon at [`daemon_address`], as Rally's `rally-rooms` session on this machine.
    pub fn here(cwd: &str) -> Self {
        DaemonRooms {
            address: daemon_address(),
            id: service_id("rooms"),
            cwd: cwd.to_owned(),
            limit: ROOM_LIMIT,
        }
    }

    /// Runs `work` on a connection with Rally's session registered on it, and deletes the session
    /// after, whatever `work` gave.
    fn as_service<T>(
        &self,
        room: &str,
        doing: &str,
        work: impl FnOnce(&MykoClient, Instant) -> Result<T, String>,
    ) -> Result<T, String> {
        // Before anything reaches the daemon: Rally only ever touches a rally's own room.
        crate::rally_room::only_rally_rooms(room)?;
        self.as_service_unchecked(doing, work)
    }

    /// [`Self::as_service`] without Rally's own room check: for [`Self::set_members_unchecked`].
    fn as_service_unchecked<T>(
        &self,
        doing: &str,
        work: impl FnOnce(&MykoClient, Instant) -> Result<T, String>,
    ) -> Result<T, String> {
        let dial = Dial::prepare(&self.address, self.limit)?;
        marshal_entities::link();
        let until = Instant::now() + self.limit;
        let client = MykoClient::new_with_auto_reconnect(false);
        let sessions = client.watch_query_state::<GetAllSessions>(GetAllSessions {});
        dial.apply(&client);
        let done = (|| {
            wait(until, || {
                if let Some(error) = sessions.error().get() {
                    return Some(Err(format!(
                        "the daemon at {} refused a query: {error}",
                        self.address
                    )));
                }
                sessions.ready().get().then_some(Ok(()))
            })
            .unwrap_or_else(|| {
                Err(dial.explain(format!(
                    "no roster from the daemon at {} within {}s",
                    self.address,
                    self.limit.as_secs()
                )))
            })?;
            let me = register_service(
                &client,
                &|| sessions.items().get(),
                &self.id,
                &self.cwd,
                doing,
                until,
                self.limit,
            )?;
            let done = work(&client, until);
            unregister_service(&client, me);
            done
        })();
        client.close();
        done
    }
}

/// The roster's rows as [`crate::rally_room::wanted`] reads them, reached by [`recipient`]'s rule.
pub fn room_rows(
    sessions: &[Arc<Session>],
    nicknames: &[Arc<SessionNickname>],
    watchers: &[Arc<WakeWatcher>],
    now_ms: i64,
) -> Vec<crate::rally_room::Row> {
    room_rows_with(sessions, &HashMap::new(), nicknames, watchers, now_ms)
}

/// [`room_rows`], with each session's usage limit by id (RAL-258): a limited session is never
/// stale, as [`reach`] has it.
pub fn room_rows_with(
    sessions: &[Arc<Session>],
    limits: &HashMap<String, UsageLimit>,
    nicknames: &[Arc<SessionNickname>],
    watchers: &[Arc<WakeWatcher>],
    now_ms: i64,
) -> Vec<crate::rally_room::Row> {
    sessions
        .iter()
        .map(|s| {
            let id = s.id.0.as_ref();
            crate::rally_room::Row {
                session_id: id.to_owned(),
                nickname: nicknames
                    .iter()
                    .find(|n| n.id.0.as_ref() == id)
                    .map_or_else(|| marshal_entities::nickname(id), |n| n.nickname.clone()),
                reach: reach_of(s, limits, watchers, now_ms),
                service: s.kind.as_deref() == Some(SERVICE_KIND),
            }
        })
        .collect()
}

impl DaemonRooms {
    /// `SetRoomMembers` without Rally's own room check, so a test can see the daemon's (RAL-233's
    /// e2e). Nothing else calls it.
    #[doc(hidden)]
    pub fn set_members_unchecked(
        &self,
        room: &str,
        name: &str,
        sessions: &std::collections::BTreeSet<String>,
    ) -> Result<Value, String> {
        use crate::marshal_rooms::{SetRoomMembers, SetRoomMembersResult};
        self.as_service_unchecked("keeping the rally's room", |client, until| {
            let result =
                client.send_command::<SetRoomMembers, SetRoomMembersResult>(&SetRoomMembers {
                    room_id: RoomId(Arc::from(room)),
                    name: name.to_owned(),
                    description: Some("The open rally's teams, kept by Rally (RAL-233)".to_owned()),
                    session_ids: sessions
                        .iter()
                        .map(|id| SessionId(Arc::from(id.as_str())))
                        .collect(),
                    as_session: None,
                });
            let ids = |ids: &[SessionId]| -> Vec<String> {
                ids.iter().map(|id| id.0.to_string()).collect()
            };
            wait(until, || match result.get() {
                Some(Ok(result)) => Some(Ok(json!({
                    "created": result.created,
                    "added": ids(&result.added),
                    "removed": ids(&result.removed),
                    "skipped": ids(&result.skipped),
                }))),
                Some(Err(error)) => Some(Err(format!("the daemon refused: {error}"))),
                None => None,
            })
            .unwrap_or_else(|| Err(format!("no answer within {}s", self.limit.as_secs())))
        })
    }
}

impl crate::rally_room::Rooms for DaemonRooms {
    fn roster(&self) -> Result<Vec<crate::rally_room::Row>, String> {
        let dial = Dial::prepare(&self.address, self.limit)?;
        marshal_entities::link();
        let until = Instant::now() + self.limit;
        let client = MykoClient::new_with_auto_reconnect(false);
        let sessions = client.watch_query_raw_state(all_sessions_raw());
        let nicknames =
            client.watch_query_state::<GetAllSessionNicknames>(GetAllSessionNicknames {});
        let watchers = client.watch_query_state::<GetAllWakeWatchers>(GetAllWakeWatchers {});
        dial.apply(&client);
        let rows = wait(until, || {
            if let Some(error) = sessions
                .error()
                .get()
                .or_else(|| nicknames.error().get())
                .or_else(|| watchers.error().get())
            {
                return Some(Err(format!(
                    "the daemon at {} refused a query: {error}",
                    self.address
                )));
            }
            (sessions.ready().get() && nicknames.ready().get() && watchers.ready().get()).then(
                || {
                    let (rows, limits) = decode_sessions(&sessions.items().get());
                    Ok(room_rows_with(
                        &rows,
                        &limits,
                        &nicknames.items().get(),
                        &watchers.items().get(),
                        now_ms(),
                    ))
                },
            )
        })
        .unwrap_or_else(|| {
            Err(dial.explain(format!(
                "no roster from the daemon at {} within {}s",
                self.address,
                self.limit.as_secs()
            )))
        });
        client.close();
        rows
    }

    fn set_members(
        &self,
        room: &str,
        name: &str,
        sessions: &std::collections::BTreeSet<String>,
    ) -> Result<Value, String> {
        crate::rally_room::only_rally_rooms(room)?;
        self.set_members_unchecked(room, name, sessions)
    }

    fn close(&self, room: &str) -> Result<bool, String> {
        use crate::marshal_rooms::{CloseRoom, CloseRoomResult};
        self.as_service(room, "closing the rally's room", |client, until| {
            let result = client.send_command::<CloseRoom, CloseRoomResult>(&CloseRoom {
                room_id: RoomId(Arc::from(room)),
                as_session: None,
            });
            wait(until, || match result.get() {
                Some(Ok(result)) => Some(Ok(result.closed)),
                Some(Err(error)) => Some(Err(format!("the daemon refused: {error}"))),
                None => None,
            })
            .unwrap_or_else(|| Err(format!("no answer within {}s", self.limit.as_secs())))
        })
    }

    fn broadcast(&self, room: &str, body: &str) -> Result<Value, String> {
        self.as_service(room, "broadcasting", |client, until| {
            let result = client.send_command::<BroadcastMessage, BroadcastMessageResult>(
                &BroadcastMessage {
                    to_room_id: RoomId(Arc::from(room)),
                    response_required: false,
                    body: body.to_owned(),
                    as_session: None,
                },
            );
            wait(until, || match result.get() {
                Some(Ok(result)) => Some(Ok(json!({
                    "message_id": result.message_id.0.to_string(),
                    "room": result.to_room_id.0.to_string(),
                    "recipients": result.total,
                    "delivered": result.delivered.len(),
                    "failed": result.failed.len(),
                }))),
                Some(Err(error)) => Some(Err(format!("the daemon refused the broadcast: {error}"))),
                None => None,
            })
            .unwrap_or_else(|| {
                Err(format!(
                    "no answer to the broadcast within {}s: it may have been delivered",
                    self.limit.as_secs()
                ))
            })
        })
    }
}

/// Polls `ready` until it gives a value or `until` passes.
fn wait<T>(until: Instant, mut ready: impl FnMut() -> Option<T>) -> Option<T> {
    loop {
        if let Some(value) = ready() {
            return Some(value);
        }
        if Instant::now() >= until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// How long after its last hook a session that no shim backs and that holds no wait is still
/// reached (RAL-253): Marshal's own window for a session that's still hooking (MAR-139's
/// `KEPT_STALE_AFTER`, 10 minutes), measured as it measures it, from the hook stamps
/// `last_activity_at` and `last_tool_at`. Such a session, with a harness that has no shim, or
/// whose shim hasn't attached yet, gets a message or a room's broadcast at its next hook
/// (MAR-134). Marshal's `last_heard_at` would say it more exactly, but Rally decodes the roster
/// with `marshal-entities` 0.60.2, which doesn't have that field (it's Castor's, since MAR-134),
/// so it's dropped; it differs from these only at hooks that just wait for mail, and a waiting
/// session is live by its wait anyway.
pub const HOOK_ACTIVE_WITHIN_MS: i64 = 10 * 60 * 1000;

/// How a roster row can be reached, weakest first (RAL-202, RAL-253).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// Nothing live backs it: a hook-only leftover.
    Stale,
    /// Nothing live backs it now, but it's parked on its usage limit (MAR-165, RAL-258): Marshal
    /// holds its mail until it runs again, so it's still the session a name means.
    Limited,
    /// No shim and no wait, but a hook reached the daemon within [`HOOK_ACTIVE_WITHIN_MS`].
    Hooked,
    /// Bound to a shim's connection with a real pid, or holding a wait the daemon has now.
    Live,
}

/// A row's [`Reach`], from what the roster records of it, its latest hook stamp, and whether it's
/// parked on its usage limit (RAL-258), which only keeps a row that would be stale from being so.
pub fn reach(
    bound_with_pid: bool,
    waiting: bool,
    last_hook_at: Option<i64>,
    limited: bool,
    now_ms: i64,
) -> Reach {
    if bound_with_pid || waiting {
        Reach::Live
    } else if last_hook_at.is_some_and(|at| now_ms.saturating_sub(at) < HOOK_ACTIVE_WITHIN_MS) {
        Reach::Hooked
    } else if limited {
        Reach::Limited
    } else {
        Reach::Stale
    }
}

/// A session's [`Reach`] on a roster read at `now_ms`.
fn reach_of(
    session: &Session,
    limits: &HashMap<String, UsageLimit>,
    watchers: &[Arc<WakeWatcher>],
    now_ms: i64,
) -> Reach {
    reach(
        session.client_id.is_some() && session.pid != 0,
        watchers
            .iter()
            .any(|w| w.id.0.as_ref() == session.id.0.as_ref() && w.until > now_ms),
        session.last_activity_at.max(session.last_tool_at),
        limits.contains_key(session.id.0.as_ref()),
        now_ms,
    )
}

/// The session `to` names: an exact session id, or the one non-service session whose nickname it
/// is. A name two sessions hold is refused rather than guessed.
pub fn recipient(
    sessions: &[Arc<Session>],
    nicknames: &[Arc<SessionNickname>],
    watchers: &[Arc<WakeWatcher>],
    now_ms: i64,
    to: &str,
) -> Result<SessionId, String> {
    recipient_with(sessions, &HashMap::new(), nicknames, watchers, now_ms, to)
}

/// [`recipient`], with each session's usage limit by id (RAL-258): a session parked on its limit
/// is still the one its name means, never a stale leftover; Marshal holds the message until it
/// runs again.
pub fn recipient_with(
    sessions: &[Arc<Session>],
    limits: &HashMap<String, UsageLimit>,
    nicknames: &[Arc<SessionNickname>],
    watchers: &[Arc<WakeWatcher>],
    now_ms: i64,
    to: &str,
) -> Result<SessionId, String> {
    let to = to.trim();
    let teams: Vec<&Arc<Session>> = sessions
        .iter()
        .filter(|s| s.kind.as_deref() != Some(SERVICE_KIND))
        .collect();
    if let Some(session) = teams.iter().find(|s| s.id.0.as_ref() == to) {
        return Ok(session.id.clone());
    }
    let named: Vec<&&Arc<Session>> = teams
        .iter()
        .filter(|s| {
            let id = s.id.0.as_ref();
            nicknames
                .iter()
                .find(|n| n.id.0.as_ref() == id)
                .map_or_else(|| marshal_entities::nickname(id), |n| n.nickname.clone())
                .eq_ignore_ascii_case(to)
        })
        .collect();
    // A nickname reaches a live session only (RAL-202): bound to a shim's connection, or with a
    // wait the daemon holds now; or, failing one, a session a hook reached lately (RAL-253). A
    // leftover holding the same name is never the one meant, and a live session holding it wins
    // over one only hooked lately. As `shims::stale` has it.
    let best = named
        .iter()
        .map(|s| reach_of(s, limits, watchers, now_ms))
        .max()
        .unwrap_or(Reach::Stale);
    let stale_only = !named.is_empty() && best == Reach::Stale;
    let named: Vec<&&Arc<Session>> = named
        .into_iter()
        .filter(|s| best > Reach::Stale && reach_of(s, limits, watchers, now_ms) == best)
        .collect();
    match named.as_slice() {
        [one] => Ok(one.id.clone()),
        [] if stale_only => Err(format!(
            "{to} isn't on Marshal's roster as a live session: only a stale row (no shim bound, no wait, no hook in 10 minutes) holds the name"
        )),
        [] => Err(format!("{to} isn't on Marshal's roster")),
        _ => Err(format!(
            "{to} names {} sessions on Marshal's roster, so it's ambiguous",
            named.len()
        )),
    }
}

/// Where a designated name is reached on Marshal (RAL-199): the nickname of a live roster row, and
/// the names passed through on the way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub to: String,
    /// From the designated name to `to`, each step a session record of the open rally.
    pub chain: Vec<String>,
    /// The record numbers of those steps.
    pub records: Vec<u64>,
}

/// The live session a designated name (a watchman's, as the operator signed it) now is, found only
/// through the open rally's session records: the name itself if it's on the roster, or else the
/// session recorded as succeeding it, and so on. Routing only: it confers nothing. Never a guess by
/// directory or project; with no such chain to a live row, `Err` says why and nothing is sent.
pub fn route(designated: &str, open_rally: &Value, live: &[String]) -> Result<Route, String> {
    let is_live = |name: &str| live.iter().any(|n| n.eq_ignore_ascii_case(name));
    let mut current = designated.trim().to_owned();
    let mut chain = vec![current.clone()];
    let mut records = Vec::new();
    let records_of = open_rally["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    loop {
        if is_live(&current) {
            return Ok(Route {
                to: current,
                chain,
                records,
            });
        }
        // The latest record naming a successor to `current` that isn't a removal.
        let next = records_of
            .iter()
            .filter(|r| r["remove"] != json!(true))
            .filter(|r| {
                r["succeeds"]
                    .as_str()
                    .is_some_and(|old| old.eq_ignore_ascii_case(&current))
            })
            .max_by_key(|r| r["seq"].as_u64().unwrap_or(0));
        let Some(next) = next else {
            let how = if chain.len() == 1 {
                String::new()
            } else {
                format!(" (followed {})", chain.join(" → "))
            };
            return Err(format!(
                "can't find {designated} on Marshal: {current} isn't on the roster, and no session \
                 of the open rally is recorded as succeeding it{how}"
            ));
        };
        let Some(name) = next["session"].as_str().map(str::to_owned) else {
            return Err(format!(
                "a session record for {current}'s successor names no session"
            ));
        };
        if chain.iter().any(|seen| seen.eq_ignore_ascii_case(&name)) {
            return Err(format!(
                "can't find {designated} on Marshal: the succession records loop ({} → {name})",
                chain.join(" → ")
            ));
        }
        records.push(next["seq"].as_u64().unwrap_or(0));
        chain.push(name.clone());
        current = name;
    }
}

/// What a connection to the daemon dials, and the bearer it presents (RAL-252). A plain `ws://`
/// address is dialled as it is, with the bearer only when it's this host ([`plain_bearer`]). A `wss://` one is a `marshal-daemon
/// --tls`: it needs the daemon's certificate pinned and a token, read the way `marshal-shim` reads
/// them (`marshal-tls`): the pin from `MARSHAL_TLS_PIN`, `marshal/tls-pin` or the pairing; the
/// token from `MARSHAL_TOKEN`, the pairing or the daemon host's `marshal/local-token`. myko's
/// client then dials a pinned loopback tunnel to the daemon.
struct Dial {
    address: String,
    bearer: Option<String>,
    /// For `wss://`: the daemon's `host:port` and the pin, to say why a connection failed.
    tls: Option<(String, marshal_tls::Pin)>,
}

/// The bearer for a plain `ws://` address: this machine's, only when the address is this host
/// (`marshal-tls`'s rule, as the shim and marshal-launch apply it), since on the network it would
/// go in clear. A plain daemon checks no token, so sending one changes nothing there.
fn plain_bearer(address: &str, sources: &marshal_tls::Sources<'_>) -> Option<String> {
    marshal_tls::Dial::Plain(address.to_owned())
        .carries_bearer()
        .then(|| marshal_tls::bearer(sources))
        .flatten()
}

/// Never prints the bearer itself.
impl std::fmt::Debug for Dial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dial")
            .field("address", &self.address)
            .field("bearer", &self.bearer.as_ref().map(|_| "<set>"))
            .field("tls", &self.tls)
            .finish()
    }
}

impl Dial {
    /// For a plain address, checks something answers at it within `limit`, as before. For `wss://`,
    /// reads the pin and the bearer and starts the tunnel, without connecting to the daemon: the
    /// first connection is the real one, so the daemon's TLS front logs nothing for a probe, and
    /// [`Self::explain`] says why when it fails. `Err` says what's missing, naming what to fix.
    fn prepare(address: &str, limit: Duration) -> Result<Self, String> {
        Self::prepare_with(OwnMarshal::from_env().as_ref(), address, limit)
    }

    /// With `own`, the Marshal Rally started: it's asked first whether it takes the token, since a refusal
    /// through the tunnel only looks like no answer. A Marshal that asks for none is never settled for.
    fn prepare_with(
        own: Option<&OwnMarshal>,
        address: &str,
        limit: Duration,
    ) -> Result<Self, String> {
        let Some(own) = own else {
            return Self::prepare_from(address, limit, &marshal_tls::Sources::system());
        };
        let (authority, _) = marshal_tls::split_wss(address)
            .ok_or_else(|| format!("{address} isn't an address of Rally's own Marshal"))?;
        own.takes_messages(&authority)?;
        own.with_sources(|sources| Self::prepare_from(address, limit, sources))?
    }

    fn prepare_from(
        address: &str,
        limit: Duration,
        sources: &marshal_tls::Sources<'_>,
    ) -> Result<Self, String> {
        let Some((authority, _)) = marshal_tls::split_wss(address) else {
            reachable(address, limit)?;
            return Ok(Self {
                address: address.to_owned(),
                bearer: plain_bearer(address, sources),
                tls: None,
            });
        };
        marshal_tls::install_provider();
        let pin = marshal_tls::pin(sources)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| marshal_tls::no_pin_message(address, sources))?;
        let bearer = marshal_tls::bearer(sources).ok_or_else(|| {
            format!(
                "no bearer token for {address}: pair this machine (`marshal-shim pair <code>`), \
                 or set MARSHAL_TOKEN"
            )
        })?;
        match marshal_tls::dial(address, sources).map_err(|error| error.to_string())? {
            marshal_tls::Dial::Tunnel(tunnel) => Ok(Self {
                address: tunnel,
                bearer: Some(bearer),
                tls: Some((authority, pin)),
            }),
            marshal_tls::Dial::Plain(_) | marshal_tls::Dial::NoPin(_) => {
                Err(marshal_tls::no_pin_message(address, sources))
            }
        }
    }

    /// Why a connection made through this dial failed: for `wss://`, a pinned handshake with the
    /// daemon, so a wrong pin is said as one with where it came from, and an unreachable daemon as
    /// unreachable (through the tunnel, both only look like a refused connection). Otherwise, or
    /// when the handshake succeeds (the daemon is there but didn't answer), `failed` as it is.
    fn explain(&self, failed: String) -> String {
        match &self.tls {
            Some((authority, pin)) => match handshake(authority, pin, EXPLAIN_LIMIT) {
                Err(why) => why,
                Ok(()) => failed,
            },
            None => failed,
        }
    }

    /// Points `client` at the daemon, with the bearer when there is one.
    fn apply(&self, client: &MykoClient) {
        if let Some(token) = &self.bearer
            && let Err(error) = client.set_bearer_token(token.clone())
        {
            eprintln!("rally: marshal: can't set the bearer token: {error}");
        }
        client.set_address(Some(self.address.clone()));
    }
}

/// How long [`Dial::explain`]'s handshake may take.
const EXPLAIN_LIMIT: Duration = Duration::from_secs(5);

/// A TLS handshake with the daemon at `authority`, pinned: a wrong pin is said here, with where it
/// came from, since through the tunnel it would only look like a refused connection.
fn handshake(authority: &str, pin: &marshal_tls::Pin, limit: Duration) -> Result<(), String> {
    use std::net::{TcpStream, ToSocketAddrs as _};
    let unreachable =
        |why: String| format!("the daemon at wss://{authority} couldn't be reached ({why})");
    let addrs: Vec<_> = authority
        .to_socket_addrs()
        .map_err(|error| unreachable(error.to_string()))?
        .collect();
    let mut last = String::from("no address");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, limit) {
            Ok(tcp) => {
                return marshal_tls::connect_https_pinned(tcp, &pin.value)
                    .map(drop)
                    .map_err(|error| {
                        format!(
                            "{}; the pin is from {}",
                            marshal_tls::handshake_failure(authority, &error),
                            pin.source
                        )
                    });
            }
            Err(error) => last = error.to_string(),
        }
    }
    Err(unreachable(last))
}

/// `Err` when nothing accepts a TCP connection at `address`'s host and port within `limit`.
fn reachable(address: &str, limit: Duration) -> Result<(), String> {
    use std::net::{TcpStream, ToSocketAddrs as _};
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    let port_default = if address.starts_with("wss://") {
        443
    } else {
        80
    };
    let with_port = if authority
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
    {
        authority.to_owned()
    } else {
        format!("{authority}:{port_default}")
    };
    let unreachable = |why: String| format!("the daemon at {address} couldn't be reached ({why})");
    let addrs: Vec<_> = with_port
        .to_socket_addrs()
        .map_err(|error| unreachable(error.to_string()))?
        .collect();
    let mut last = String::from("no address");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, limit) {
            Ok(_) => return Ok(()),
            Err(error) => last = error.to_string(),
        }
    }
    Err(unreachable(last))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// The rows of a roster from what the daemon holds, each fact under the block its source belongs
/// in: `declared` for what the session's shim said, `recorded` for the daemon's own record.
pub fn shape(
    sessions: &[Arc<Session>],
    nicknames: &[Arc<SessionNickname>],
    members: &[Arc<RoomMember>],
    watchers: &[Arc<WakeWatcher>],
    now_ms: i64,
) -> Value {
    shape_with(
        sessions,
        &HashMap::new(),
        nicknames,
        members,
        watchers,
        now_ms,
    )
}

/// [`shape`], with each session's usage limit (RAL-258) by session id: a limited session's wake
/// is `limited`, as Marshal's own roster says it, and `recorded.usage_limited` gives when and,
/// when known, when it resets. A session not in `limits` reads as before.
pub fn shape_with(
    sessions: &[Arc<Session>],
    limits: &HashMap<String, UsageLimit>,
    nicknames: &[Arc<SessionNickname>],
    members: &[Arc<RoomMember>],
    watchers: &[Arc<WakeWatcher>],
    now_ms: i64,
) -> Value {
    let services = sessions
        .iter()
        .filter(|s| s.kind.as_deref() == Some(SERVICE_KIND))
        .count();
    let rows: Vec<Value> = sessions
        .iter()
        .filter(|s| s.kind.as_deref() != Some(SERVICE_KIND))
        .map(|session| {
            let id = session.id.0.as_ref();
            // The daemon's handle, or the one it would give, as the shim shows before it's assigned.
            let nickname = nicknames
                .iter()
                .find(|n| n.id.0.as_ref() == id)
                .map(|n| n.nickname.clone())
                .unwrap_or_else(|| marshal_entities::nickname(id));
            let rooms: Vec<&str> = members
                .iter()
                .filter(|m| m.session_id == session.id)
                .map(|m| m.room_id.0.as_ref())
                .collect();
            let waiting_until = watchers
                .iter()
                .filter(|w| w.id.0.as_ref() == id && w.until > now_ms)
                .map(|w| w.until)
                .max();
            let limit = limits.get(id);
            let wake = match limit {
                Some(_) => "limited",
                None => marshal_entities::wake_state(session, watchers, now_ms).as_str(),
            };
            json!({
                "session_id": id,
                "nickname": nickname,
                "wake": wake,
                "rooms": rooms,
                "declared": {
                    "pid": session.pid,
                    "cwd": session.cwd,
                    "git_branch": session.git_branch,
                    "current_task": session.current_task,
                    "session_name": session.session_name,
                    "activity": session.activity,
                    "kind": session.kind,
                    "project": session.project,
                    "machine": session.host.as_ref().map(|host| host.name.clone()),
                    "connected_at": session.connected_at,
                    "last_activity_at": session.last_activity_at,
                    "last_tool": session.last_tool,
                    "last_tool_at": session.last_tool_at,
                },
                "recorded": {
                    // A live shim holds a connection the daemon bound the session to; a session
                    // only a hook registered has none.
                    "bound_to_connection": session.client_id.is_some(),
                    "waiting": waiting_until.is_some(),
                    "waiting_until": waiting_until,
                    "usage_limited": limit.map(|l| json!({"since": l.since_ms, "until": l.until_ms})),
                },
            })
        })
        .collect();
    // Rally's own sessions, left out so none is taken for a team, but counted.
    json!({"sessions": rows, "service_sessions": services})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing listens here: the system never hands a port this low out. One freed a moment ago can
    /// be taken by any other program (RAL-319).
    const NOWHERE: &str = "ws://127.0.0.1:1";

    /// RAL-233: a room that isn't a rally's is refused before anything reaches the daemon. The
    /// address here is one nothing listens on, so a check made after connecting would say that.
    #[test]
    fn rally_refuses_a_room_not_its_own_before_reaching_the_daemon() {
        use crate::rally_room::Rooms as _;
        let rooms = DaemonRooms {
            address: NOWHERE.into(),
            id: "rally-rooms@test".into(),
            cwd: "/".into(),
            limit: Duration::from_secs(2),
        };
        let own = |why: Result<(), String>| {
            let why = why.unwrap_err();
            assert!(why.contains("only touches its own rooms"), "{why}");
        };
        for room in ["everyone", "design", "rally:"] {
            own(rooms.set_members(room, "x", &Default::default()).map(drop));
            own(rooms.close(room).map(drop));
            own(rooms.broadcast(room, "x").map(drop));
        }
        // A rally's room does try the daemon, which isn't there.
        let tried = rooms.close("rally:40").unwrap_err();
        assert!(tried.contains("couldn't be reached"), "{tried}");
    }

    #[test]
    fn the_address_file_wins_then_each_variable_then_the_default() {
        assert_eq!(
            address_from(Some("ws://a:1\nrest"), Some("ws://b:2"), None),
            "ws://a:1"
        );
        assert_eq!(
            address_from(Some("  \n"), Some(" ws://b:2 "), Some("ws://c:3")),
            "ws://b:2"
        );
        assert_eq!(address_from(None, None, Some("ws://c:3")), "ws://c:3");
        assert_eq!(address_from(None, Some(""), None), DEFAULT_ADDRESS);
    }

    fn session(id: &str) -> Session {
        serde_json::from_value(json!({"id": id, "pid": 7, "cwd": "/w", "connectedAt": 1}))
            .expect("a session")
    }

    #[test]
    fn a_designated_name_is_routed_only_by_the_open_rally_s_records() {
        let open = json!({"sessions": [
            {"seq": 5, "session": "gilded-canyon", "succeeds": "mythic-mackerel", "remove": false},
            {"seq": 7, "session": "mega-jackdaw", "succeeds": "mellow-weevil", "remove": false},
            {"seq": 9, "session": "late-heron", "succeeds": "mega-jackdaw", "remove": true},
        ]});
        let live = ["mega-jackdaw".to_owned(), "gilded-canyon".to_owned()];
        // On the roster itself: no chain.
        let direct = route("Gilded-Canyon", &open, &live).unwrap();
        assert_eq!(
            (direct.to.as_str(), direct.records.len()),
            ("Gilded-Canyon", 0)
        );
        // Through one record; the removal isn't a successor.
        let routed = route("mellow-weevil", &open, &live).unwrap();
        assert_eq!(routed.to, "mega-jackdaw");
        assert_eq!(routed.chain, ["mellow-weevil", "mega-jackdaw"]);
        assert_eq!(routed.records, [7]);
        // No record: nothing is guessed.
        let lost = route("fiery-snapper", &open, &live).unwrap_err();
        assert!(
            lost.contains("can't find fiery-snapper on Marshal"),
            "{lost}"
        );
        // A successor that isn't live, with no further record, is no route either.
        let gone = route("mellow-weevil", &open, &["gilded-canyon".to_owned()]).unwrap_err();
        assert!(
            gone.contains("followed mellow-weevil → mega-jackdaw"),
            "{gone}"
        );
        // A loop ends.
        let looped = json!({"sessions": [
            {"seq": 1, "session": "b", "succeeds": "a"},
            {"seq": 2, "session": "a", "succeeds": "b"},
        ]});
        assert!(route("a", &looped, &[]).unwrap_err().contains("loop"));
    }

    #[test]
    fn a_recipient_is_an_id_or_one_live_team_s_nickname_never_a_service_or_a_ghost() {
        let bound = |id: &str| {
            let mut s = session(id);
            s.client_id = Some(myko::entities::client::ClientId(Arc::from(id)));
            Arc::new(s)
        };
        let mut service = session("rally-digest@Murph");
        service.kind = Some(SERVICE_KIND.into());
        service.client_id = Some(myko::entities::client::ClientId(Arc::from("svc")));
        let nick = |id: &str, name: &str| -> Arc<SessionNickname> {
            Arc::new(serde_json::from_value(json!({"id": id, "nickname": name})).unwrap())
        };
        let waiter: Arc<WakeWatcher> =
            Arc::new(serde_json::from_value(json!({"id": "hook-only", "until": 2_000})).unwrap());
        let sessions = [
            bound("s-1"),
            bound("s-2"),
            bound("s-3"),
            Arc::new(service),
            // Hook-only leftovers: no shim bound, one sharing a live team's name.
            Arc::new(session("ghost-1")),
            Arc::new(session("ghost-2")),
            // Unbound, but a hook holds a wait now: live.
            Arc::new(session("hook-only")),
        ];
        let names = [
            nick("s-1", "mega-jackdaw"),
            nick("s-2", "twin-name"),
            nick("s-3", "twin-name"),
            nick("rally-digest@Murph", "rally-digest"),
            nick("ghost-1", "mega-jackdaw"),
            nick("ghost-2", "only-a-ghost"),
            nick("hook-only", "hook-waiter"),
        ];
        let to = |name: &str| {
            recipient(
                &sessions,
                &names,
                std::slice::from_ref(&waiter),
                1_000,
                name,
            )
        };
        assert_eq!(to("s-2").unwrap().0.as_ref(), "s-2");
        // A ghost sharing a live team's name never makes it ambiguous.
        assert_eq!(to("Mega-Jackdaw").unwrap().0.as_ref(), "s-1");
        assert!(to("twin-name").unwrap_err().contains("ambiguous"));
        assert!(to("only-a-ghost").unwrap_err().contains("only a stale row"));
        assert_eq!(to("hook-waiter").unwrap().0.as_ref(), "hook-only");
        // Bound but declaring pid 0 is stale, as the viewer has it, so not a recipient by name.
        let mut zero = (*bound("z-1")).clone();
        zero.pid = 0;
        let zero = [Arc::new(zero)];
        let zero_name = [nick("z-1", "pid-zero")];
        assert!(
            recipient(&zero, &zero_name, &[], 1_000, "pid-zero")
                .unwrap_err()
                .contains("only a stale row")
        );
        assert!(to("rally-digest").unwrap_err().contains("isn't on"));
        assert!(to("rally-digest@Murph").is_err());
        // And the roster Rally shows leaves the service row out, counting it.
        let shaped = shape(&sessions, &names, &[], &[], 0);
        assert_eq!(shaped["sessions"].as_array().unwrap().len(), 6);
        assert_eq!(shaped["service_sessions"], 1);
    }

    /// RAL-253: a session only its hooks registered (no shim, pid 0, no wait) is reached by name
    /// for 10 minutes after its last hook: at 9 minutes, not at 11. A live session holding the same
    /// name wins over it, and two such sessions are ambiguous.
    #[test]
    fn a_session_a_hook_reached_lately_is_a_recipient() {
        let now = 100 * 60_000;
        let nick = |id: &str, name: &str| -> Arc<SessionNickname> {
            Arc::new(serde_json::from_value(json!({"id": id, "nickname": name})).unwrap())
        };
        let hooked = |id: &str, ago_min: i64| {
            let mut s = session(id);
            s.pid = 0;
            s.last_activity_at = Some(now - ago_min * 60_000);
            Arc::new(s)
        };
        let mut bound_new = session("s-new");
        bound_new.client_id = Some(myko::entities::client::ClientId(Arc::from("c")));
        let sessions = [
            hooked("h-9", 9),
            hooked("h-11", 11),
            hooked("h-old", 2),
            Arc::new(bound_new),
            hooked("h-a", 1),
            hooked("h-b", 3),
        ];
        let names = [
            nick("h-9", "nine-minutes"),
            nick("h-11", "eleven-minutes"),
            nick("h-old", "restarted"),
            nick("s-new", "restarted"),
            nick("h-a", "two-hooked"),
            nick("h-b", "two-hooked"),
        ];
        let to = |name: &str| recipient(&sessions, &names, &[], now, name);
        assert_eq!(to("nine-minutes").unwrap().0.as_ref(), "h-9");
        assert!(
            to("eleven-minutes")
                .unwrap_err()
                .contains("no hook in 10 minutes")
        );
        assert_eq!(to("restarted").unwrap().0.as_ref(), "s-new");
        assert!(to("two-hooked").unwrap_err().contains("ambiguous"));
        // The room reads the same rule.
        let rows = room_rows(&sessions, &names, &[], now);
        let reach_of_row = |id: &str| rows.iter().find(|r| r.session_id == id).unwrap().reach;
        assert_eq!(reach_of_row("h-9"), Reach::Hooked);
        assert_eq!(reach_of_row("h-11"), Reach::Stale);
        assert_eq!(reach_of_row("s-new"), Reach::Live);
        // A tool stamp counts as a hook too.
        assert_eq!(
            reach(false, false, Some(now - 60_000), false, now),
            Reach::Hooked
        );
        assert_eq!(reach(false, true, None, false, now), Reach::Live);
    }

    /// RAL-258: a raw row carrying MAR-165's two fields decodes as before and gives its limit; one
    /// without them, as from a daemon before MAR-165, gives none. A limited row reads `wake:
    /// limited` with `recorded.usage_limited`, as the shim's roster does; a limited session only
    /// hooks registered, long past the 10 minutes, is still reached by name and in the room, but a
    /// live session holding the same name wins over it.
    #[test]
    fn a_row_carrying_the_usage_limit_is_limited_everywhere_rally_reads_it() {
        let now = 100 * 60_000;
        let raw = |id: &str, extra: Value| {
            let mut row = json!({"id": id, "pid": 0, "cwd": "/w", "connectedAt": 1,
                                 "lastActivityAt": now - 120 * 60_000});
            for (k, v) in extra.as_object().unwrap() {
                row[k] = v.clone();
            }
            row
        };
        let (sessions, limits) = decode_sessions(&[
            raw(
                "lim",
                json!({"usageLimitedAt": now - 60 * 60_000, "usageLimitedUntil": now + 125 * 60_000}),
            ),
            raw("lim-no-reset", json!({"usageLimitedAt": now - 60 * 60_000})),
            raw("plain", json!({})),
            json!({"not": "a session"}),
        ]);
        assert_eq!(sessions.len(), 3, "a row that won't decode is left out");
        assert_eq!(
            limits.get("lim"),
            Some(&UsageLimit {
                since_ms: now - 60 * 60_000,
                until_ms: Some(now + 125 * 60_000)
            })
        );
        assert_eq!(limits["lim-no-reset"].until_ms, None);
        assert!(!limits.contains_key("plain"));

        let shaped = shape_with(&sessions, &limits, &[], &[], &[], now);
        let row = |id: &str| {
            shaped["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["session_id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(row("lim")["wake"], "limited");
        assert_eq!(
            row("lim")["recorded"]["usage_limited"],
            json!({"since": now - 60 * 60_000, "until": now + 125 * 60_000})
        );
        assert_eq!(
            row("lim-no-reset")["recorded"]["usage_limited"]["until"],
            Value::Null
        );
        assert_ne!(row("plain")["wake"], "limited");
        assert_eq!(row("plain")["recorded"]["usage_limited"], Value::Null);
        // The viewer's rule reads the same rows: the limited one isn't stale, the plain one is.
        assert_eq!(crate::shims::stale_at(&row("lim"), now), None);
        assert!(crate::shims::stale_at(&row("plain"), now).is_some());

        let nick = |id: &str, name: &str| -> Arc<SessionNickname> {
            Arc::new(serde_json::from_value(json!({"id": id, "nickname": name})).unwrap())
        };
        let mut live = session("live");
        live.client_id = Some(myko::entities::client::ClientId(Arc::from("c")));
        let mut all = sessions.clone();
        all.push(Arc::new(live));
        let names = [
            nick("lim", "parked"),
            nick("plain", "leftover"),
            nick("lim-no-reset", "restarted"),
            nick("live", "restarted"),
        ];
        let to = |name: &str| recipient_with(&all, &limits, &names, &[], now, name);
        assert_eq!(to("parked").unwrap().0.as_ref(), "lim");
        assert!(to("leftover").unwrap_err().contains("only a stale row"));
        assert_eq!(to("restarted").unwrap().0.as_ref(), "live");
        // Without the limits, as from an old daemon, the parked one is a stale leftover.
        assert!(recipient(&all, &names, &[], now, "parked").is_err());
        let rows = room_rows_with(&all, &limits, &names, &[], now);
        let reach_of_row = |id: &str| rows.iter().find(|r| r.session_id == id).unwrap().reach;
        assert_eq!(reach_of_row("lim"), Reach::Limited);
        assert_eq!(reach_of_row("plain"), Reach::Stale);
        assert_eq!(reach_of_row("live"), Reach::Live);
    }

    #[test]
    fn a_row_keeps_declared_and_recorded_apart() {
        let mut bound = session("s-1");
        bound.client_id = Some(myko::entities::client::ClientId(Arc::from("c")));
        bound.current_task = Some("RAL-199".into());
        let watcher: WakeWatcher =
            serde_json::from_value(json!({"id": "s-1", "until": 2_000})).expect("a watcher");
        let nickname: SessionNickname =
            serde_json::from_value(json!({"id": "s-1", "nickname": "upbeat-anole"}))
                .expect("a nickname");
        let shaped = shape(
            &[Arc::new(bound), Arc::new(session("s-2"))],
            &[Arc::new(nickname)],
            &[],
            &[Arc::new(watcher)],
            1_000,
        );
        let rows = shaped["sessions"].as_array().expect("rows");
        assert_eq!(rows[0]["nickname"], "upbeat-anole");
        assert_eq!(rows[0]["wake"], "waiting");
        assert_eq!(rows[0]["declared"]["current_task"], "RAL-199");
        assert_eq!(rows[0]["recorded"]["bound_to_connection"], true);
        assert_eq!(rows[0]["recorded"]["waiting_until"], 2_000);
        // With no assigned handle, the one the daemon would give, as the shim shows it.
        assert_eq!(rows[1]["nickname"], marshal_entities::nickname("s-2"));
        assert_eq!(rows[1]["recorded"]["bound_to_connection"], false);
        assert_eq!(rows[1]["recorded"]["waiting"], false);
    }

    /// RAL-252: what Rally dials. A plain address is as it was (no pin read, no bearer); a `wss://`
    /// one with no pin, or a pin that isn't one, is refused before connecting, naming what to fix.
    #[test]
    fn a_tls_address_needs_a_pin_and_a_plain_one_carries_the_token_only_to_this_host() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("marshal");
        std::fs::create_dir_all(&config).unwrap();
        // The daemon host's local token: sent over TLS or to this host, never in clear elsewhere.
        std::fs::write(config.join("local-token"), "secret\n").unwrap();
        let files = |name: &str| vec![config.join(name)];
        let no_env = |_: &str| None;
        let sources = marshal_tls::Sources {
            env: &no_env,
            files: &files,
        };

        // Plain: dialled as it is; to this host with the token, as the shim's hooks are; an
        // unreachable one says so as before.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let plain = format!("ws://{}", listener.local_addr().unwrap());
        let dial = Dial::prepare_from(&plain, Duration::from_secs(2), &sources).unwrap();
        assert_eq!(dial.address, plain);
        assert_eq!(dial.bearer.as_deref(), Some("secret"));
        assert!(!format!("{dial:?}").contains("secret"), "{dial:?}");
        for (address, carries) in [
            ("ws://localhost:6155", true),
            ("ws://[::1]:6155", true),
            ("ws://murph:6155", false),
            ("ws://192.0.2.10:6155", false),
            ("ws://localhost.example.org:6155", false),
        ] {
            assert_eq!(
                plain_bearer(address, &sources).is_some(),
                carries,
                "{address}"
            );
        }
        let gone = Dial::prepare_from(NOWHERE, Duration::from_secs(2), &sources).unwrap_err();
        assert!(gone.contains("couldn't be reached"), "{gone}");

        // TLS with no pin: names the file to put it in, without connecting.
        let tls = "wss://127.0.0.1:1";
        let none = Dial::prepare_from(tls, Duration::from_secs(2), &sources).unwrap_err();
        assert_eq!(
            none,
            format!(
                "no TLS pin for {tls}: set MARSHAL_TLS_PIN, or put the daemon's fingerprint in {}",
                config.join("tls-pin").display()
            )
        );

        // A pin variable that isn't a fingerprint is refused, naming the variable.
        let bad_env = |name: &str| (name == "MARSHAL_TLS_PIN").then(|| "nothex".to_owned());
        let sources = marshal_tls::Sources {
            env: &bad_env,
            files: &files,
        };
        let bad = Dial::prepare_from(tls, Duration::from_secs(2), &sources).unwrap_err();
        assert_eq!(bad, "MARSHAL_TLS_PIN isn't a 64-character hex fingerprint");
    }
}
