use std::collections::BTreeSet;
use std::path::Path;

use clap::Parser;
use clap::error::ErrorKind;
use hotlap::cargo_cli::{CargoCli, normalize_cargo_args};
use hotlap::cli::Cli;

#[test]
fn readme_documents_primary_commands() {
    let readme = std::fs::read_to_string("README.md").expect("README.md");

    for command in [
        "hotlap profile -- <command...>",
        "hotlap profile --kind cpu -- <command...>",
        "hotlap profile --kind heap -- <command...>",
        "hotlap profile --kind memory -- <command...>",
        "hotlap profile --kind offcpu -- <command...>",
        "hotlap profile --kind syscalls -- <command...>",
        "hotlap profile --kind latency -- <command...>",
        "hotlap profile --kind async -- <command...>",
        "hotlap heap -- <command...>",
        "hotlap syscalls -- <command...>",
        "cargo hotlap cpu -- --tui",
        "cargo hotlap --profile profiling cpu -- --tui",
        "hotlap plumbing fold <perf.data>",
        "hotlap plumbing flamegraph <perf.data>",
        "hotlap plumbing summarize <artifact-dir>",
        "scripts/hotlap-bench",
        "hotlap plumbing parse perf summary <perf.data>",
        "hotlap plumbing parse flamegraph summary <flamegraph.svg>",
    ] {
        assert!(readme.contains(command), "README missing {command}");
    }
}

fn existing_doc_paths() -> Vec<&'static str> {
    let mut paths = vec!["README.md"];
    if Path::new("skills/hotlap/SKILL.md").exists() {
        paths.push("skills/hotlap/SKILL.md");
    }
    paths
}

#[test]
fn documented_cli_examples_parse_against_current_cli() {
    for doc_path in existing_doc_paths() {
        let content = std::fs::read_to_string(doc_path).expect(doc_path);
        let mut checked = 0usize;

        for line in shell_code_block_lines(&content) {
            let tokens = tokenize_doc_command(line);
            if tokens.first().map(String::as_str) == Some("hotlap") {
                checked += 1;
                if let Err(error) = Cli::try_parse_from(&tokens) {
                    assert!(
                        matches!(
                            error.kind(),
                            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
                        ),
                        "{doc_path}: invalid hotlap command `{line}`: {error}"
                    );
                }
            } else if tokens.first().map(String::as_str) == Some("cargo")
                && tokens.get(1).map(String::as_str) == Some("hotlap")
            {
                checked += 1;
                let normalized = normalize_cargo_args(tokens);
                if let Err(error) = CargoCli::try_parse_from(&normalized) {
                    assert!(
                        matches!(
                            error.kind(),
                            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
                        ),
                        "{doc_path}: invalid cargo hotlap command `{line}`: {error}"
                    );
                }
            }
        }

        assert!(checked > 0, "{doc_path}: expected documented CLI examples");
    }
}

#[test]
fn readme_relative_links_exist_and_are_packaged() {
    let readme = std::fs::read_to_string("README.md").expect("README.md");
    let cargo_toml = std::fs::read_to_string("Cargo.toml").expect("Cargo.toml");
    let excluded = parse_cargo_excludes(&cargo_toml);
    let anchors = heading_anchors(&readme);

    for target in markdown_links(&readme) {
        if target.starts_with("http://")
            || target.starts_with("https://")
            || target.starts_with("mailto:")
        {
            continue;
        }
        if let Some(anchor) = target.strip_prefix('#') {
            assert!(
                anchors.contains(anchor),
                "README broken anchor link: #{anchor}"
            );
            continue;
        }

        let (path_part, anchor_part) = target.split_once('#').unwrap_or((&target, ""));
        assert!(
            Path::new(path_part).exists(),
            "README relative link target does not exist: {path_part}"
        );
        assert!(
            !is_excluded(path_part, &excluded),
            "README relative link target is excluded from packaged crate: {path_part}"
        );
        if !anchor_part.is_empty() && path_part == "README.md" {
            assert!(
                anchors.contains(anchor_part),
                "README broken self-anchor link: {target}"
            );
        }
    }
}

#[test]
fn docs_contain_no_stale_pyroclast_references() {
    for doc_path in existing_doc_paths() {
        let content = std::fs::read_to_string(doc_path).expect(doc_path);
        assert!(
            !content.to_ascii_lowercase().contains("pyroclast"),
            "{doc_path} still references stale `pyroclast` name"
        );
    }
}

fn shell_code_block_lines(markdown: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut in_sh_block = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if let Some(fence) = trimmed.strip_prefix("```") {
            if in_sh_block {
                in_sh_block = false;
            } else {
                in_sh_block = matches!(fence.trim(), "sh" | "bash" | "shell");
            }
            continue;
        }
        if in_sh_block && !trimmed.is_empty() && !trimmed.starts_with('#') {
            lines.push(trimmed);
        }
    }
    lines
}

fn tokenize_doc_command(line: &str) -> Vec<String> {
    let command_part = line.split(" >").next().unwrap_or(line);
    command_part
        .split_whitespace()
        .map(|token| match token {
            "PID" => "1234".to_string(),
            other => other.to_string(),
        })
        .collect()
}

fn markdown_links(markdown: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut in_code_block = false;
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
            continue;
        }
        if in_code_block {
            continue;
        }
        let mut rest = line;
        while let Some(open_bracket) = rest.find('[') {
            rest = &rest[open_bracket + 1..];
            let Some(close_bracket) = rest.find("](") else {
                break;
            };
            let after_open_paren = &rest[close_bracket + 2..];
            let Some(close_paren) = after_open_paren.find(')') else {
                break;
            };
            let target = after_open_paren[..close_paren].trim();
            if !target.is_empty() {
                links.push(target.to_string());
            }
            rest = &after_open_paren[close_paren + 1..];
        }
    }
    links
}

fn heading_anchors(markdown: &str) -> BTreeSet<String> {
    let mut anchors = BTreeSet::new();
    let mut in_code_block = false;
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
            continue;
        }
        if in_code_block {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            let heading = trimmed.trim_start_matches('#').trim();
            if !heading.is_empty() {
                let mut slug = String::new();
                for ch in heading.chars() {
                    if ch.is_ascii_alphanumeric() {
                        slug.push(ch.to_ascii_lowercase());
                    } else if ch == ' ' || ch == '-' {
                        slug.push('-');
                    }
                }
                anchors.insert(slug);
            }
        }
    }
    anchors
}

fn parse_cargo_excludes(cargo_toml: &str) -> Vec<String> {
    let mut excludes = Vec::new();
    let mut in_exclude = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("exclude = [") {
            in_exclude = true;
            continue;
        }
        if in_exclude {
            if trimmed.starts_with(']') {
                break;
            }
            if let Some(quoted) = trimmed
                .trim_end_matches(',')
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
            {
                excludes.push(quoted.to_string());
            }
        }
    }
    excludes
}

fn is_excluded(path: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| {
        if let Some(dir) = pattern.strip_suffix("/**") {
            path == dir || path.starts_with(&format!("{dir}/"))
        } else if let Some(prefix) = pattern.strip_suffix('*') {
            path.starts_with(prefix)
        } else {
            path == pattern
        }
    })
}
