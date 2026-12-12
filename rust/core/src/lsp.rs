//! One-shot client for project language servers over stdio.
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::Args;
use serde_json::{Value, json};

use crate::rpc::{self, Frame, Peer};

#[derive(Args)]
pub(crate) struct Action {
    /// File to open, relative to the working directory
    file: PathBuf,
    /// Language identifier sent in didOpen (defaults to the file extension)
    #[arg(long)]
    language: Option<String>,
    /// One-based line in the file
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    line: u32,
    /// One-based UTF-16 column
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    column: u32,
    #[arg(long, default_value = "hover", value_parser = ["hover", "definition", "references", "symbols", "completion"])]
    request: String,
    #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..=120))]
    timeout: u64,
    /// Language server command and arguments, after --
    #[arg(last = true, required = true)]
    server: Vec<String>,
}

pub(crate) fn run(cwd: &Path, action: Action) -> Result<u8> {
    let file = cwd
        .join(&action.file)
        .canonicalize()
        .context("Cannot open LSP input file")?;
    ensure!(
        file.is_file() && file.starts_with(cwd),
        "The LSP file must be inside the current folder"
    );
    ensure!(
        file.metadata()?.len() <= 4_000_000,
        "LSP input file exceeds 4 MB"
    );
    let text = std::fs::read_to_string(&file)?;
    let root = reqwest::Url::from_directory_path(cwd)
        .ok()
        .context("Invalid workspace URI")?;
    let uri = reqwest::Url::from_file_path(&file)
        .ok()
        .context("Invalid document URI")?;
    let language = action.language.as_deref().unwrap_or_else(|| {
        match file.extension().and_then(|e| e.to_str()) {
            Some("rs") => "rust",
            Some("py") => "python",
            Some("ts") => "typescript",
            Some("tsx") => "typescriptreact",
            Some("js") => "javascript",
            Some("jsx") => "javascriptreact",
            Some("md") => "markdown",
            Some("c" | "h") => "c",
            Some("cpp" | "cc" | "hpp") => "cpp",
            Some(ext) => ext,
            _ => "plaintext",
        }
    });
    let (method, params) = if action.request == "symbols" {
        (
            "textDocument/documentSymbol".into(),
            json!({"textDocument":{"uri":uri.as_str()}}),
        )
    } else {
        let mut params = json!({"textDocument":{"uri":uri.as_str()},
            "position":{"line":action.line-1,"character":action.column-1}});
        if action.request == "references" {
            params["context"] = json!({"includeDeclaration":true});
        }
        (format!("textDocument/{}", action.request), params)
    };
    let (exe, args) = action
        .server
        .split_first()
        .context("Missing language server command")?;
    let result: Value = crate::backend::runtime()?.block_on(async {
        let mut peer = Peer::open(rpc::command(exe, args, cwd), Frame::ContentLength, Duration::from_secs(action.timeout))?;
        let init = peer.call("initialize", json!({"processId":std::process::id(), "rootUri":root.as_str(),
            "capabilities":{"general":{"positionEncodings":["utf-16"]}},
            "workspaceFolders":[{"uri":root.as_str(),"name":cwd.file_name().and_then(|s| s.to_str()).unwrap_or("workspace")}] })).await?;
        ensure!(init["capabilities"]["positionEncoding"].as_str().is_none_or(|v| v == "utf-16"),
            "The language server did not agree to UTF-16 positions");
        peer.notify("initialized", json!({})).await?;
        peer.notify("textDocument/didOpen", json!({"textDocument":{"uri":uri.as_str(),"languageId":language,
            "version":1,"text":text}})).await?;
        let output = peer.call(&method, params).await;
        let _ = peer.notify("textDocument/didClose", json!({"textDocument":{"uri":uri.as_str()}})).await;
        let _ = peer.call("shutdown", Value::Null).await;
        let _ = peer.notify("exit", Value::Null).await;
        peer.close().await;
        output
    })?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(0)
}
