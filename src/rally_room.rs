//! A rally's own room on Marshal (RAL-233): `rally:<seq>`, the open rally's record number, holding
//! the live session of each team in the rally. Marshal wakes a room's members when something is
//! broadcast to it (MAR-108), so `rally broadcast` reaches every team in the rally and nobody else.
//!
//! Rally decides who is in it, and the daemon only stores it. Each pass, [`wanted`] works out the
//! room's whole membership from the open rally and Marshal's roster, and Rally sets the room to
//! exactly that. So a team that joins, leaves or restarts under a new session is kept in step by
//! the next pass, and a missed pass is healed by the one after. At close the room is closed.
//!
//! Who is in: the rally's members as the viewer has them ([`crate::web::rally_members`]: listed,
//! added, removed, and successors of a restarted session), each reached through its live roster
//! row the way a direct message is ([`crate::marshal::recipient`]'s rule: bound to a shim's
//! connection, or waiting now; failing one, a session a hook reached in the last 10 minutes,
//! RAL-253, which gets the room's broadcast at its next hook). Never a service row, never a stale
//! one. A name that no such row holds is left out; a name more than one row holds at its best reach
//! is ambiguous and also left out, and both are said, so the room never holds a guess.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::marshal::Reach;

/// The prefix Marshal reserves for these rooms, so no agent's own `join_room` can make one.
pub const PREFIX: &str = "rally:";

/// `Err` unless `room` is a rally's room: `rally:` and a record number, nothing else. Rally checks
/// it before any room operation reaches Marshal, so it can only ever touch its own rooms, whatever
/// the daemon allows (its `BroadcastMessage` takes any room).
pub fn only_rally_rooms(room: &str) -> Result<(), String> {
    match room.strip_prefix(PREFIX) {
        Some(seq) if !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()) => Ok(()),
        _ => Err(format!(
            "Rally only touches its own rooms, `{PREFIX}<record>`, and {room:?} isn't one"
        )),
    }
}

/// The room of the rally opened at record `seq`.
pub fn room_id(seq: u64) -> String {
    format!("{PREFIX}{seq}")
}

/// A roster row as [`wanted`] reads it: what Rally needs of a Marshal session to place it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub session_id: String,
    pub nickname: String,
    /// How it can be reached ([`crate::marshal::reach`]): live, a hook lately (RAL-253), or stale.
    pub reach: crate::marshal::Reach,
    /// One of Rally's own `service` rows, never a team.
    pub service: bool,
}

/// The room's membership: the session ids to set, and each rally member the room can't hold, with
/// why.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wanted {
    pub sessions: BTreeSet<String>,
    pub left_out: BTreeMap<String, String>,
}

impl Wanted {
    pub fn to_json(&self) -> Value {
        json!({"sessions": self.sessions, "left_out": self.left_out})
    }
}

/// Who the open rally's room should hold, from the open rally (as the viewer serves it) and the
/// roster's rows.
pub fn wanted(open: &Value, rows: &[Row]) -> Wanted {
    let fold = |name: &str| name.trim().to_lowercase();
    let teams: Vec<&Row> = rows.iter().filter(|row| !row.service).collect();
    // Successors are detected only against who is on the roster now, as the viewer has it.
    let on_roster: BTreeSet<String> = teams
        .iter()
        .filter(|row| row.reach > Reach::Stale)
        .map(|row| fold(&row.nickname))
        .collect();
    let members = crate::web::rally_members(open, Some(&on_roster));
    let mut out = Wanted::default();
    for name in &members.names {
        let named: Vec<&&Row> = teams
            .iter()
            .filter(|row| fold(&row.nickname) == *name)
            .collect();
        // The best-reached rows holding the name: a live one wins over one only hooked lately
        // (RAL-253), and either over a stale one.
        let best = named
            .iter()
            .map(|row| row.reach)
            .max()
            .unwrap_or(Reach::Stale);
        let live: Vec<&&Row> = named
            .iter()
            .copied()
            .filter(|row| best > Reach::Stale && row.reach == best)
            .collect();
        match live.as_slice() {
            [one] => {
                out.sessions.insert(one.session_id.clone());
            }
            [] if !named.is_empty() => {
                out.left_out.insert(
                    name.clone(),
                    "only a stale row (no shim bound, no wait, no hook in 10 minutes) holds the name"
                        .to_owned(),
                );
            }
            [] => {
                // A member a successor stands in for isn't missing: the successor is in.
                if !members.successions.iter().any(|s| s.succeeds == *name) {
                    out.left_out
                        .insert(name.clone(), "not on Marshal's roster".to_owned());
                }
            }
            many => {
                out.left_out.insert(
                    name.clone(),
                    format!(
                        "{} live sessions hold the name, so it's ambiguous",
                        many.len()
                    ),
                );
            }
        }
    }
    out
}

/// How long a room set unchanged goes before it's set again anyway, in case the daemon restarted
/// and lost it.
pub const REFRESH_MS: i64 = 10 * 60 * 1000;

/// What the keeper needs of Marshal, so it can be tried against a stand-in.
pub trait Rooms {
    /// The roster's rows.
    fn roster(&self) -> Result<Vec<Row>, String>;
    /// Makes `room` hold exactly `sessions`, creating it if it's missing. Its answer, as the daemon
    /// gave it.
    fn set_members(
        &self,
        room: &str,
        name: &str,
        sessions: &BTreeSet<String>,
    ) -> Result<Value, String>;
    /// Removes `room` and its members: `true` if there was one.
    fn close(&self, room: &str) -> Result<bool, String>;
    /// Sends `body` to every member of `room`. Its answer, as the daemon gave it.
    fn broadcast(&self, room: &str, body: &str) -> Result<Value, String>;
}

/// The keeper's memory between passes: the room it last set, to whom and when, and whether the
/// last closed rally's room has been seen to since the service started.
#[derive(Debug, Default)]
pub struct Keeper {
    set: Option<(String, BTreeSet<String>, i64)>,
    swept: bool,
}

impl Keeper {
    /// The room the keeper last set, if any.
    pub fn room(&self) -> Option<&str> {
        self.set.as_ref().map(|(room, _, _)| room.as_str())
    }

    /// One pass: with a rally open, set its room to who [`wanted`] says, when that changed or
    /// [`REFRESH_MS`] passed; with none, close the room it last set. On its first pass with no
    /// rally open it closes the last closed rally's room, in case the service was down at the
    /// close. `open` is the open rally as the ledger serializes it; `last_closed` the record that
    /// opened the latest closed rally. What it did is the answer, for the log.
    pub fn pass(
        &mut self,
        rooms: &dyn Rooms,
        open: Option<&Value>,
        last_closed: Option<u64>,
        now_ms: i64,
    ) -> Value {
        let mut did = Vec::new();
        let want_room = open.and_then(|open| open["seq"].as_u64()).map(room_id);
        // A room no longer the open rally's (closed, or another opened since) is closed first.
        if let Some((room, _, _)) = &self.set
            && Some(room) != want_room.as_ref()
        {
            let room = room.clone();
            match rooms.close(&room) {
                Ok(closed) => {
                    did.push(json!({"closed": room, "was_there": closed}));
                    self.set = None;
                }
                Err(why) => return json!({"did": did, "error": format!("closing {room}: {why}")}),
            }
        }
        let (Some(open), Some(room)) = (open, want_room) else {
            if !self.swept
                && let Some(seq) = last_closed
            {
                let room = room_id(seq);
                match rooms.close(&room) {
                    Ok(closed) => {
                        did.push(json!({"closed": room, "was_there": closed}));
                        self.swept = true;
                    }
                    Err(why) => {
                        return json!({"did": did, "error": format!("closing {room}: {why}")});
                    }
                }
            }
            return json!({"did": did});
        };
        self.swept = true;
        let rows = match rooms.roster() {
            Ok(rows) => rows,
            Err(why) => {
                return json!({"did": did, "room": room, "error": format!("the roster: {why}")});
            }
        };
        let wanted = wanted(open, &rows);
        let fresh = self.set.as_ref().is_some_and(|(r, sessions, at)| {
            *r == room && *sessions == wanted.sessions && now_ms - at < REFRESH_MS
        });
        if !fresh {
            let name = format!("rally {}", open["name"].as_str().unwrap_or_default());
            match rooms.set_members(&room, name.trim(), &wanted.sessions) {
                Ok(answer) => {
                    did.push(json!({"set": room, "answer": answer}));
                    self.set = Some((room.clone(), wanted.sessions.clone(), now_ms));
                }
                Err(why) => {
                    return json!({"did": did, "room": room, "wanted": wanted.to_json(),
                                  "error": format!("setting {room}: {why}")});
                }
            }
        }
        json!({"did": did, "room": room, "wanted": wanted.to_json()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, nickname: &str) -> Row {
        Row {
            session_id: id.to_owned(),
            nickname: nickname.to_owned(),
            reach: Reach::Live,
            service: false,
        }
    }

    fn open(teams: &[&str]) -> Value {
        json!({"seq": 40, "teams": teams})
    }

    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        rows: Vec<Row>,
        calls: RefCell<Vec<String>>,
        fail: bool,
    }

    impl Rooms for Fake {
        fn roster(&self) -> Result<Vec<Row>, String> {
            self.calls.borrow_mut().push("roster".into());
            if self.fail {
                Err("down".into())
            } else {
                Ok(self.rows.clone())
            }
        }
        fn set_members(
            &self,
            room: &str,
            _: &str,
            sessions: &BTreeSet<String>,
        ) -> Result<Value, String> {
            let ids: Vec<&str> = sessions.iter().map(String::as_str).collect();
            self.calls
                .borrow_mut()
                .push(format!("set {room} {}", ids.join(",")));
            Ok(json!({}))
        }
        fn close(&self, room: &str) -> Result<bool, String> {
            self.calls.borrow_mut().push(format!("close {room}"));
            if self.fail {
                Err("down".into())
            } else {
                Ok(true)
            }
        }
        fn broadcast(&self, _: &str, _: &str) -> Result<Value, String> {
            unreachable!()
        }
    }

    impl Fake {
        fn took(&self) -> Vec<String> {
            self.calls
                .borrow_mut()
                .drain(..)
                .filter(|c| c != "roster")
                .collect()
        }
    }

    #[test]
    fn the_keeper_sets_at_open_only_on_change_and_closes_at_close() {
        let mut fake = Fake {
            rows: vec![row("s-a", "amber-fox")],
            ..Fake::default()
        };
        let mut keeper = Keeper::default();
        let mut rally = open(&["amber-fox", "blue-heron"]);
        keeper.pass(&fake, Some(&rally), None, 0);
        assert_eq!(fake.took(), ["set rally:40 s-a"]);
        keeper.pass(&fake, Some(&rally), None, 1000);
        assert!(fake.took().is_empty(), "unchanged, so not set again");
        fake.rows.push(row("s-b", "blue-heron"));
        keeper.pass(&fake, Some(&rally), None, 2000);
        assert_eq!(fake.took(), ["set rally:40 s-a,s-b"]);
        keeper.pass(&fake, Some(&rally), None, 2000 + REFRESH_MS);
        assert_eq!(fake.took(), ["set rally:40 s-a,s-b"], "refreshed");
        rally["sessions"] = json!([{"session": "amber-fox", "remove": true, "note": "out"}]);
        keeper.pass(&fake, Some(&rally), None, 3000 + REFRESH_MS);
        assert_eq!(fake.took(), ["set rally:40 s-b"]);
        keeper.pass(&fake, None, Some(40), 4000 + REFRESH_MS);
        assert_eq!(fake.took(), ["close rally:40"]);
        assert_eq!(keeper.room(), None);
        keeper.pass(&fake, None, Some(40), 5000 + REFRESH_MS);
        assert!(fake.took().is_empty(), "closed once");
    }

    #[test]
    fn a_rally_closed_while_the_service_was_down_has_its_room_closed_once() {
        let fake = Fake::default();
        let mut keeper = Keeper::default();
        keeper.pass(&fake, None, Some(12), 0);
        keeper.pass(&fake, None, Some(12), 1);
        assert_eq!(fake.took(), ["close rally:12"]);
    }

    #[test]
    fn a_new_rally_s_room_replaces_the_last_one_s() {
        let fake = Fake {
            rows: vec![row("s-a", "amber-fox")],
            ..Fake::default()
        };
        let mut keeper = Keeper::default();
        keeper.pass(&fake, Some(&open(&["amber-fox"])), None, 0);
        let mut next = open(&["amber-fox"]);
        next["seq"] = json!(90);
        keeper.pass(&fake, Some(&next), Some(40), 1);
        assert_eq!(
            fake.took(),
            ["set rally:40 s-a", "close rally:40", "set rally:90 s-a"]
        );
    }

    #[test]
    fn a_failed_pass_is_said_and_tried_again() {
        let mut fake = Fake {
            rows: vec![row("s-a", "amber-fox")],
            fail: true,
            ..Fake::default()
        };
        let mut keeper = Keeper::default();
        let said = keeper.pass(&fake, Some(&open(&["amber-fox"])), None, 0);
        assert!(said["error"].as_str().unwrap().contains("roster"));
        assert_eq!(keeper.room(), None);
        fake.fail = false;
        keeper.pass(&fake, Some(&open(&["amber-fox"])), None, 1);
        assert_eq!(fake.took(), ["set rally:40 s-a"]);
    }

    #[test]
    fn the_room_is_named_by_the_rally_s_record() {
        assert_eq!(room_id(6389), "rally:6389");
        assert!(room_id(1).starts_with(PREFIX));
        assert_eq!(only_rally_rooms(&room_id(6389)), Ok(()));
    }

    #[test]
    fn only_a_rally_s_own_room_may_be_touched() {
        for room in [
            "everyone",
            "design",
            "rally:",
            "rally:x",
            "RALLY:40",
            "rally:40 ",
            "project:rally",
            "rally:4-0",
        ] {
            assert!(only_rally_rooms(room).is_err(), "{room}");
        }
    }

    #[test]
    fn each_listed_team_s_live_session_is_in_and_nobody_else() {
        let rows = [
            row("s-a", "Amber-Fox"),
            row("s-b", "blue-heron"),
            row("s-x", "not-in-it"),
            Row {
                service: true,
                ..row("rally-digest@m", "amber-fox")
            },
        ];
        let got = wanted(&open(&["amber-fox", "Blue-Heron"]), &rows);
        assert_eq!(got.sessions, ["s-a", "s-b"].map(String::from).into());
        assert!(got.left_out.is_empty());
    }

    /// RAL-253: a session only its hooks registered, with a hook in the last 10 minutes, is in;
    /// a live row holding the same name wins over it; two such rows are ambiguous.
    #[test]
    fn a_recently_hooked_session_is_in_and_a_live_one_wins_over_it() {
        let hooked = |id: &str, name: &str| Row {
            reach: Reach::Hooked,
            ..row(id, name)
        };
        let rows = [
            hooked("h-1", "hooks-only"),
            hooked("h-old", "restarted"),
            row("s-new", "restarted"),
            hooked("h-2", "two-hooked"),
            hooked("h-3", "two-hooked"),
        ];
        let got = wanted(&open(&["hooks-only", "restarted", "two-hooked"]), &rows);
        assert_eq!(got.sessions, ["h-1", "s-new"].map(String::from).into());
        assert_eq!(got.left_out.len(), 1, "{:?}", got.left_out);
        assert!(got.left_out["two-hooked"].contains("ambiguous"));
    }

    #[test]
    fn a_stale_missing_or_ambiguous_name_is_left_out_and_said() {
        let rows = [
            Row {
                reach: Reach::Stale,
                ..row("s-old", "stale-one")
            },
            row("s-1", "twice"),
            row("s-2", "twice"),
        ];
        let got = wanted(&open(&["stale-one", "gone", "twice"]), &rows);
        assert!(got.sessions.is_empty());
        assert_eq!(got.left_out.len(), 3);
        assert!(got.left_out["stale-one"].contains("stale"));
        assert!(got.left_out["gone"].contains("not on"));
        assert!(got.left_out["twice"].contains("ambiguous"));
    }

    #[test]
    fn added_and_removed_sessions_follow_the_rally_s_records() {
        let mut rally = open(&["amber-fox", "blue-heron"]);
        rally["sessions"] = json!([
            {"session": "blue-heron", "remove": true, "note": "done"},
            {"session": "cold-wren", "note": "joins"},
        ]);
        let rows = [
            row("s-a", "amber-fox"),
            row("s-b", "blue-heron"),
            row("s-c", "cold-wren"),
        ];
        let got = wanted(&rally, &rows);
        assert_eq!(got.sessions, ["s-a", "s-c"].map(String::from).into());
    }

    #[test]
    fn a_restarted_session_s_successor_stands_in_for_it() {
        let mut rally = open(&["amber-fox"]);
        rally["sessions"] =
            json!([{"session": "dusk-owl", "succeeds": "amber-fox", "note": "restart"}]);
        let got = wanted(&rally, &[row("s-d", "dusk-owl")]);
        assert_eq!(got.sessions, ["s-d"].map(String::from).into());
        assert!(got.left_out.is_empty(), "{:?}", got.left_out);
    }
}
