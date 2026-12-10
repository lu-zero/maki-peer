//! What two daemons say to each other.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Wire {
    Hello {
        proto: u32,
        node: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Presence {
        upsert: Vec<Value>,
        remove: Vec<String>,
    },
    Message {
        id: String,
        to: String,
        remaining_ms: u64,
        record: Value,
    },
    Ack {
        id: String,
    },
    Ping {
        t: u64,
    },
    Pong {
        t: u64,
    },
    Bye {
        reason: String,
    },
}
