//! Interactive destination conflicts contain no source credentials or request data.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::model::{TaskId, TaskState};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameConflictDefault {
    #[default]
    Ask,
    Number,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CreationChoice {
    #[default]
    Ask,
    Number,
    Resume {
        id: TaskId,
        revision: u64,
    },
    ContinuePartial,
    Overwrite {
        original: crate::files::replacement::OriginalFile,
        existing: Option<ConflictTask>,
    },
}

impl From<NameConflictDefault> for CreationChoice {
    fn from(value: NameConflictDefault) -> Self {
        match value {
            NameConflictDefault::Ask => Self::Ask,
            NameConflictDefault::Number => Self::Number,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    Task,
    File,
    Partial,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictTask {
    pub id: TaskId,
    pub revision: u64,
    pub state: TaskState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameConflict {
    pub save_dir: PathBuf,
    pub file_name: String,
    pub kind: ConflictKind,
    pub existing_task: Option<ConflictTask>,
    pub can_resume: bool,
    #[serde(default)]
    pub overwrite: Option<crate::files::replacement::OriginalFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseNamePrompt {
    pub id: TaskId,
    pub nonce: [u8; 16],
    pub conflict: NameConflict,
}
