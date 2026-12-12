//! User-invoked message templates. Nothing here changes the agent's tool list or system prompt.
use std::fs;
use std::path::Path;

use crate::config::Home;
use crate::session;

const INIT: &str = "Look through this repository and write an AGENTS.md at its root for coding agents that work here: \
how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and \
the conventions and rules that matter here. Keep it short and specific to this repository. If there \
is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS";

const REVIEW: &str = "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful \
reviewer would: bugs, missed cases, and anything that does not do what it seems to mean, most \
important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS";

fn body(text: &str) -> &str {
    let mut lines = text.lines();
    if lines.next().is_some_and(|s| s.trim() == "---") {
        let start = text.find('\n').map_or(text.len(), |i| i + 1);
        let mut offset = start;
        for line in text[start..].split_inclusive('\n') {
            offset += line.len();
            if line.trim() == "---" {
                return &text[offset..];
            }
        }
    }
    text
}

pub(super) fn expand(home: &Home, cwd: &Path, trusted: bool, text: &str) -> Option<String> {
    let raw = text.strip_prefix('/')?;
    let (name, args) = raw.split_once(char::is_whitespace).unwrap_or((raw, ""));
    let name = name.to_ascii_lowercase();
    if name.len() > 40
        || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        || super::terminal::reserved(&format!("/{name}"))
    {
        return None;
    }
    let mut dirs = vec![home.path.join("commands")];
    if trusted {
        if let Some(root) = session::git_root(cwd).filter(|path| path != cwd) {
            dirs.push(root.join(".freehand/commands"));
        }
        dirs.push(cwd.join(".freehand/commands"));
    }
    let template = dirs
        .into_iter()
        .rev()
        .find_map(|dir| {
            let path = dir.join(format!("{name}.md"));
            if !path.is_file() || path.is_symlink() {
                return None;
            }
            let source = fs::read_to_string(path).ok()?;
            Some(body(&source).to_owned())
        })
        .or_else(|| {
            session::skill_path(home, cwd, trusted, &name).map(|path| {
                format!(
                    "Use the `{name}` skill: read {} first and follow it.\n\n$ARGUMENTS",
                    path.display()
                )
            })
        })
        .or_else(|| match name.as_str() {
            "init" => Some(INIT.to_owned()),
            "review" => Some(REVIEW.to_owned()),
            _ => None,
        })?;
    let args = args.trim();
    let result = if template.contains("$ARGUMENTS") {
        template.replace("$ARGUMENTS", args)
    } else {
        format!("{}\n\n{args}", template.trim_end())
    };
    Some(result.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Edition;
    #[test]
    fn only_trusted_project_templates_override_user_commands() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, &root.path().join("app")).unwrap();
        let cwd = root.path().join("project");
        let project = cwd.join(".freehand/commands");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(home.path.join("commands")).unwrap();
        fs::write(home.path.join("commands/sample.md"), "Global").unwrap();
        fs::write(
            project.join("sample.md"),
            "---\r\ndescription: hidden\r\n---\r\nLocal $ARGUMENTS!",
        )
        .unwrap();
        fs::write(project.join("undo.md"), "cannot shadow builtins").unwrap();
        assert_eq!(
            expand(&home, &cwd, false, "/sample x").as_deref(),
            Some("Global\n\nx")
        );
        assert_eq!(
            expand(&home, &cwd, true, "/sample x").as_deref(),
            Some("Local x!")
        );
        assert_eq!(expand(&home, &cwd, true, "/undo"), None);
        assert_eq!(expand(&home, &cwd, false, " /review"), None);
        assert!(
            expand(&home, &cwd, false, "/review this file")
                .unwrap()
                .ends_with("this file")
        );
    }
}
