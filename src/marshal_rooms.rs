//! Marshal's room commands for Rally (MAR-110, paired with RAL-233), declared here until a
//! `marshal-entities` release carries them. A myko command's wire name is its struct name, and these
//! match the daemon's field for field, so the daemon takes them as its own. Remove this module when
//! Rally's `marshal-entities` pin moves to a version that has them: two commands of one name can't
//! both be registered.
//!
//! Rally only sends these. Its own myko server never listens (docs/design.md), so the handlers
//! below are never reached; they refuse, to be safe.

use myko::command::{CommandContext, CommandError, CommandHandler};
use myko::myko_command;
use serde::{Deserialize, Serialize};

use marshal_entities::{RoomId, SessionId};

/// Makes the room `room_id` hold exactly `session_ids`, creating it if it's missing. Only a
/// `service`/`rally` caller, and only on a `rally:` room.
#[myko_command(SetRoomMembersResult)]
pub struct SetRoomMembers {
    pub room_id: RoomId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub session_ids: Vec<SessionId>,
    #[serde(default, rename = "asSession", skip_serializing_if = "Option::is_none")]
    pub as_session: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetRoomMembersResult {
    pub room_id: RoomId,
    pub created: bool,
    pub added: Vec<SessionId>,
    pub removed: Vec<SessionId>,
    /// Asked for, but not on the roster.
    pub skipped: Vec<SessionId>,
}

/// Deletes the room `room_id` and its members. Only a `service`/`rally` caller, and only on a
/// `rally:` room.
#[myko_command(CloseRoomResult)]
pub struct CloseRoom {
    pub room_id: RoomId,
    #[serde(default, rename = "asSession", skip_serializing_if = "Option::is_none")]
    pub as_session: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseRoomResult {
    /// Whether there was a room to close.
    pub closed: bool,
}

fn not_here(ctx: &CommandContext) -> CommandError {
    CommandError::new(
        ctx.req.tx.to_string(),
        ctx.command_id.to_string(),
        "Rally sends this to Marshal's daemon; it doesn't serve it".to_owned(),
    )
}

impl CommandHandler for SetRoomMembers {
    fn execute(self, ctx: CommandContext) -> Result<Self::Result, CommandError> {
        Err(not_here(&ctx))
    }
}

impl CommandHandler for CloseRoom {
    fn execute(self, ctx: CommandContext) -> Result<Self::Result, CommandError> {
        Err(not_here(&ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// The daemon reads these by their wire names (MAR-110), so a rename here breaks them.
    #[test]
    fn the_commands_are_named_and_shaped_as_the_daemon_has_them() {
        use myko::command::CommandIdStatic as _;
        assert_eq!(SetRoomMembers::COMMAND_ID, "SetRoomMembers");
        assert_eq!(CloseRoom::COMMAND_ID, "CloseRoom");
        let set = SetRoomMembers {
            room_id: RoomId(Arc::from("rally:40")),
            name: "rally Friday".into(),
            description: None,
            session_ids: vec![SessionId(Arc::from("s-a"))],
            as_session: None,
        };
        assert_eq!(
            serde_json::to_value(&set).unwrap(),
            serde_json::json!({"roomId": "rally:40", "name": "rally Friday", "sessionIds": ["s-a"]})
        );
        let answer: SetRoomMembersResult = serde_json::from_value(serde_json::json!({
            "roomId": "rally:40", "created": true, "added": ["s-a"], "removed": [], "skipped": []
        }))
        .unwrap();
        assert!(answer.created);
        assert_eq!(
            serde_json::to_value(CloseRoom {
                room_id: RoomId(Arc::from("rally:40")),
                as_session: None
            })
            .unwrap(),
            serde_json::json!({"roomId": "rally:40"})
        );
    }
}
