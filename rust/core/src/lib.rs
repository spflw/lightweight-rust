#[cfg(unix)]
mod acp;
mod auth;
pub mod backend;
pub mod cli;
mod config;
mod engine;
mod gemini;
mod lsp;
mod mcp;
mod provider;
mod rpc;
mod session;
#[cfg(unix)]
mod snapshots;
#[cfg(windows)]
#[path = "snapshots_windows.rs"]
mod snapshots;
mod tools;
#[cfg(windows)]
mod windows;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Edition {
    Lightweight,
    Darkmode,
}

impl Edition {
    pub fn name(self) -> &'static str {
        match self {
            Self::Lightweight => "lightweight",
            Self::Darkmode => "darkmode",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Lightweight => "Lightweight",
            Self::Darkmode => "Darkmode",
        }
    }

    fn from_config(value: &serde_json::Value) -> Self {
        if value == "lightweight" {
            Self::Lightweight
        } else {
            Self::Darkmode
        }
    }
}

fn expand_home(path: &Path) -> PathBuf {
    if let Ok(relative) = path.strip_prefix("~")
        && let Some(home) = std::env::home_dir()
    {
        return home.join(relative);
    }
    path.into()
}

fn hash(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[cfg(windows)]
fn timestamp(format: &std::ffi::CStr) -> String {
    windows::stamp(format, false)
}

#[cfg(unix)]
fn timestamp(format: &std::ffi::CStr) -> String {
    // Session IDs and environment dates use the local timezone, like the reference.
    unsafe {
        let seconds = libc::time(std::ptr::null_mut());
        let mut local = std::mem::zeroed();
        let mut buf = [0u8; 64];
        let count = if libc::localtime_r(&seconds, &mut local).is_null() {
            0
        } else {
            libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), &local)
        };
        String::from_utf8_lossy(&buf[..count]).into_owned()
    }
}

fn random_hex<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("Could not get random bytes"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn read_json(path: &Path) -> Result<serde_json::Value> {
    serde_json::from_slice(
        &std::fs::read(path).with_context(|| format!("Cannot read {}", path.display()))?,
    )
    .map_err(|err| {
        anyhow::anyhow!(
            "Invalid JSON in {} (line {}, column {})",
            path.display(),
            err.line(),
            err.column()
        )
    })
}
