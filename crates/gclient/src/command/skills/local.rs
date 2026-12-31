//! Local skill scaffolding and validation.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write as _};
use std::path::Path;

use gobby_skills::parser::{inspect_skill, is_skill_slug, MAX_SKILL_MD_BYTES};
use serde_json::json;

use super::{pretty_json, stdout};
use crate::command::click::{Click, ValueOption};
use crate::command::operator::{escape_terminal_text, OperatorOutput};

const INIT: Click<'_> = Click {
    command: "skills init",
    usage: "Usage: gobby skills init [OPTIONS]\n",
};
const NEW: Click<'_> = Click {
    command: "skills new",
    usage: "Usage: gobby skills new [OPTIONS] NAME\n",
};
const VALIDATE: Click<'_> = Click {
    command: "skills validate",
    usage: "Usage: gobby skills validate [OPTIONS] PATH\n",
};

pub(super) fn init(args: &[String], cwd: &Path) -> OperatorOutput {
    let parsed = match INIT.parse(args, &[], &[]) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return INIT.help(concat!(
            "\n  Initialize skills directory for the current project.\n",
            "\nOptions:\n  --help  Show this message and exit.\n",
        ));
    }
    if let Err(output) = INIT.exact_positions(&parsed.positions, &[]) {
        return output;
    }
    let root = cwd.join(".gobby");
    if let Err(error) = fs::create_dir_all(&root) {
        return failure(&format!("Error: {error}"));
    }
    let message = match fs::create_dir(root.join("skills")) {
        Ok(()) => "Created .gobby/skills/",
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            "Skills directory already exists: .gobby/skills/"
        }
        Err(error) => return failure(&format!("Error: {error}")),
    };
    stdout(format!("{message}\n\nSkills initialized successfully!\n"))
}

pub(super) fn new(args: &[String], cwd: &Path) -> OperatorOutput {
    let options = [ValueOption {
        long: "--description",
        short: Some("-d"),
    }];
    let parsed = match NEW.parse(args, &[], &options) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return NEW.help(concat!(
            "\n  Create a new skill scaffold.\n",
            "\n  NAME is the skill name (lowercase, hyphens allowed).\n",
            "\n  Creates a new skill directory with: - SKILL.md with frontmatter template -\n",
            "  scripts/ directory for helper scripts - assets/ directory for images and\n",
            "  files - references/ directory for documentation\n",
            "\nOptions:\n  -d, --description TEXT  Skill description\n",
            "  --help                  Show this message and exit.\n",
        ));
    }
    if let Err(output) = NEW.exact_positions(&parsed.positions, &["NAME"]) {
        return output;
    }
    let name = parsed.positions[0];
    if !is_skill_slug(name) || name.ends_with('\n') {
        return failure(&format!(
            "Error: Invalid skill name '{name}'. Name must be lowercase letters, digits, and hyphens only. \
             Must start with a letter and cannot have leading/trailing or consecutive hyphens."
        ));
    }
    let default_description;
    let description = match parsed.value("--description") {
        Some(description) => description,
        None => {
            default_description = format!("Description for {name}");
            &default_description
        }
    };
    let path = cwd.join(name);
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let absolute = path.canonicalize().unwrap_or(path);
            return failure(&format!(
                "Directory already exists: {name} ({})",
                absolute.display()
            ));
        }
        Err(error) => return failure(&format!("Error: {error}")),
    }
    if let Err(error) = write_scaffold(&path, name, description) {
        return failure(&format!("Error: {error}"));
    }
    stdout(format!(
        "Created skill scaffold: {name}/\n  - {name}/SKILL.md\n  - {name}/scripts/\n  - {name}/assets/\n  - {name}/references/\n"
    ))
}

fn write_scaffold(path: &Path, name: &str, description: &str) -> io::Result<()> {
    let mut word_start = true;
    let title: String = name
        .chars()
        .map(|character| {
            let out = if character == '-' {
                ' '
            } else if word_start {
                character.to_ascii_uppercase()
            } else {
                character
            };
            word_start = !character.is_ascii_alphabetic();
            out
        })
        .collect();
    let document = |scalar: &str| {
        format!(
            "---\nname: {name}\ndescription: {scalar}\nversion: \"1.0.0\"\n\
             metadata:\n  skillport:\n    category: general\n    tags: []\n    alwaysApply: false\n\
             \x20 gobby:\n    triggers: []\n---\n\n# {title}\n\n## Overview\n\n{description}\n\n\
             ## Instructions\n\nAdd your skill instructions here.\n\n\
             ## Examples\n\nProvide usage examples here.\n"
        )
    };
    let mut contents = document(description);
    if description.contains(['\n', '\r'])
        || !inspect_skill(contents.as_bytes())
            .is_ok_and(|(skill, _)| skill.description == description)
    {
        contents = document(&json!(description).to_string());
    }
    let mut created = Vec::new();
    let result = (|| {
        for name in ["scripts", "assets", "references"] {
            let directory = path.join(name);
            fs::create_dir(&directory)?;
            created.push(directory);
        }
        let file = path.join("SKILL.md");
        let mut writer = File::create_new(&file)?;
        if let Err(error) = writer.write_all(contents.as_bytes()) {
            drop(writer);
            let _ = fs::remove_file(file);
            return Err(error);
        }
        Ok(())
    })();
    if result.is_err() {
        for directory in created.into_iter().rev() {
            let _ = fs::remove_dir(directory);
        }
        let _ = fs::remove_dir(path);
    }
    result
}

pub(super) fn validate(args: &[String], cwd: &Path) -> OperatorOutput {
    let parsed = match VALIDATE.parse(args, &["--json"], &[]) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return VALIDATE.help(concat!(
            "\n  Validate a SKILL.md file against the Agent Skills specification.\n",
            "\n  PATH is the path to a SKILL.md file or directory containing one.\n",
            "\n  Validates: - name: max 64 chars, lowercase + hyphens only - description: max\n",
            "  1024 chars, non-empty - version: semver pattern (if provided) - category:\n",
            "  lowercase alphanumeric + hyphens (if provided) - tags: list of strings, each\n",
            "  max 64 chars (if provided)\n",
            "\nOptions:\n  --json  Output as JSON\n  --help  Show this message and exit.\n",
        ));
    }
    if let Err(output) = VALIDATE.exact_positions(&parsed.positions, &["PATH"]) {
        return output;
    }
    let path = parsed.positions[0];
    let json_output = parsed.has("--json");
    let source = cwd.join(path);
    if !source.exists() {
        return load_error(path, "Path not found", json_output, true);
    }
    let (file, display_path) = if source.is_dir() {
        (source.join("SKILL.md"), Path::new(path).join("SKILL.md"))
    } else {
        (source, Path::new(path).to_path_buf())
    };
    let error = |message: &str| load_error(path, message, json_output, false);
    let metadata = match fs::symlink_metadata(&file) {
        Ok(metadata) => metadata,
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => {
            return error(&format!("{path}: SKILL.md not found in directory"));
        }
        Err(cause) => return error(&format!("{}: {cause}", display_path.display())),
    };
    if metadata.is_symlink() {
        return error(&format!(
            "{}: SKILL.md must not be a symlink",
            display_path.display()
        ));
    }
    if !metadata.is_file() {
        return error(&format!(
            "{}: SKILL.md must be a regular file",
            display_path.display()
        ));
    }
    let mut bytes = Vec::new();
    if let Err(cause) = File::open(file).and_then(|file| {
        file.take(MAX_SKILL_MD_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
    }) {
        return error(&format!("{}: {cause}", display_path.display()));
    }
    let (skill, errors) = match inspect_skill(&bytes) {
        Ok(result) => result,
        Err(cause) => {
            return error(&format!(
                "{}: Failed to parse skill: {cause}",
                display_path.display()
            ));
        }
    };
    let valid = errors.is_empty();
    if json_output {
        return json_report(
            json!({"valid": valid, "errors": errors, "warnings": skill.warnings,
                   "path": path, "skill_name": skill.name}),
            i32::from(!valid),
        );
    }
    let name = escape_terminal_text(&skill.name);
    let mut output = if valid {
        format!("✓ Valid: {name}\n")
    } else {
        format!("✗ Invalid: {name}\n\nErrors:\n")
    };
    for message in errors {
        let _ = writeln!(output, "  - {}", escape_terminal_text(&message));
    }
    if !skill.warnings.is_empty() {
        output.push_str("\nWarnings:\n");
        for message in skill.warnings {
            let _ = writeln!(output, "  - {}", escape_terminal_text(&message));
        }
    }
    OperatorOutput {
        exit: i32::from(!valid),
        stdout: output,
        ..OperatorOutput::default()
    }
}

fn load_error(path: &str, message: &str, json_output: bool, missing: bool) -> OperatorOutput {
    if json_output {
        let payload = format!(
            "{{\"error\": {}, \"path\": {}}}\n",
            super::ascii_json(&json!(message).to_string()),
            super::ascii_json(&json!(path).to_string())
        );
        return OperatorOutput {
            exit: 1,
            stdout: payload,
            ..OperatorOutput::default()
        };
    }
    let message = if missing {
        format!("Error: {message}: {path}")
    } else {
        format!("Error loading skill: {message}")
    };
    OperatorOutput {
        exit: 1,
        stdout: format!("{}\n", escape_terminal_text(&message)),
        ..OperatorOutput::default()
    }
}

fn json_report(value: serde_json::Value, exit: i32) -> OperatorOutput {
    match pretty_json(&value) {
        Ok(value) => OperatorOutput {
            exit,
            stdout: format!("{value}\n"),
            ..OperatorOutput::default()
        },
        Err(error) => OperatorOutput::from_error(error),
    }
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("{}\n", escape_terminal_text(message)),
        ..OperatorOutput::default()
    }
}
