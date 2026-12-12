//! Windows preview: do not claim a reversible Git checkpoint until the
//! private snapshot store and path handling have Windows runtime coverage.
use crate::config::Home;
use crate::session::Session;
use anyhow::{Result, bail};
use std::path::Path;

pub(crate) struct WorkdirTurn;
impl WorkdirTurn {
    pub(crate) fn enter(_: &Path, _: &Session) -> Result<Self> {
        Ok(Self)
    }
}

pub(crate) struct Checkpoint;
impl Checkpoint {
    pub(crate) fn begin(_: &Home, _: &Session, _: &Path) -> Result<Option<Self>> {
        Ok(None)
    }
    pub(crate) fn finish(self, _: &Session) -> Result<()> {
        Ok(())
    }
}

pub(crate) fn change(_: &Session, _: bool) -> Result<String> {
    bail!("Git checkpoints (/diff and /undo) are not supported in this Windows preview.")
}
