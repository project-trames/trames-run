// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Annotations, Result};
use alloc::{format, string::String};
use serde::{Deserialize, Serialize};

/// Also used as a single directory component on the Linux host.
pub fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 255
        || matches!(id, "." | "..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
    {
        return Err(format!("invalid container ID {id:?}"));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Creating,
    Created,
    Running,
    Paused,
    Stopped,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub oci_version: String,
    pub id: String,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub bundle: String,
    #[serde(default, skip_serializing_if = "Annotations::is_empty")]
    pub annotations: Annotations,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Ready,
    Start,
    Pause,
    Resume,
    Kill,
    Exec,
    Exit,
    Delete,
}

impl Status {
    /// Side effects happen only after the owner accepts the transition.
    /// Exit is also valid during startup failure or sandbox death.
    pub fn transition(self, op: Operation) -> Result<Self> {
        use Operation::*;
        use Status::*;
        match (self, op) {
            (Creating, Ready) => Ok(Created),
            (Created, Start) | (Paused, Resume) => Ok(Running),
            (Running, Pause) => Ok(Paused),
            (Created | Running | Paused, Kill) | (Running, Exec) | (Stopped, Delete) => Ok(self),
            (Creating | Created | Running | Paused, Exit) => Ok(Stopped),
            _ => Err(format!("cannot {op:?} container in {self:?} state").to_ascii_lowercase()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ids_are_single_components() {
        for id in ["", ".", "..", "a/b", "a\0b", "x y", &"a".repeat(256)] {
            assert!(validate_id(id).is_err(), "{id:?}");
        }
        validate_id("redis.main-0_1+abc").unwrap();
    }
    #[test]
    fn lifecycle() {
        use Operation::*;
        use Status::*;
        let mut s = Creating;
        for op in [Ready, Kill, Start, Exec, Pause, Kill, Resume, Exit, Delete] {
            s = s.transition(op).unwrap();
        }
        assert_eq!(s, Stopped);
        for s in [Creating, Created, Running, Paused] {
            assert!(s.transition(Delete).is_err());
            assert_eq!(s.transition(Exit), Ok(Stopped));
        }
        for s in [Creating, Running, Paused, Stopped] {
            assert!(s.transition(Start).is_err());
        }
        assert!(Stopped.transition(Kill).is_err());
        assert!(Paused.transition(Exec).is_err());
    }
}
