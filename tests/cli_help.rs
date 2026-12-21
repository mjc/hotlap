use clap::CommandFactory;
use hotlap::cargo_cli::CargoCli;
use hotlap::cli::Cli;

const TOP_LEVEL_MODES: [&str; 8] = [
    "memory", "cpu", "offcpu", "latency", "async", "profile", "analyze", "plumbing",
];

const CARGO_MODES: [&str; 5] = ["memory", "cpu", "offcpu", "latency", "async"];

fn render(mut command: clap::Command) -> String {
    command.render_help().to_string()
}

fn render_long(mut command: clap::Command) -> String {
    command.render_long_help().to_string()
}

fn assert_described(command: &clap::Command, expected: &[&str]) {
    let mut described = Vec::new();
    for sub in command
        .get_subcommands()
        .filter(|sub| sub.get_name() != "help")
    {
        let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
        assert!(
            !about.trim().is_empty(),
            "subcommand {} has no about text",
            sub.get_name()
        );
        described.push(sub.get_name());
    }
    for name in expected {
        assert!(
            described.contains(name),
            "help is missing subcommand {name}: {described:?}"
        );
    }
}

fn assert_contains(help: &str, needles: &[&str]) {
    for needle in needles {
        assert!(
            help.contains(*needle),
            "help is missing {needle:?}:\n{help}"
        );
    }
}

fn assert_line_width(help: &str) {
    for line in help.lines() {
        assert!(
            line.chars().count() <= 100,
            "help line exceeds 100 columns: {line:?}"
        );
    }
}

fn subcommand(command: &clap::Command, path: &[&str]) -> clap::Command {
    let mut current = command;
    for name in path {
        current = current
            .find_subcommand(*name)
            .unwrap_or_else(|| panic!("missing subcommand {name}"));
    }
    current.clone()
}

#[test]
fn hotlap_help_describes_every_mode() {
    let command = Cli::command();
    assert_described(&command, &TOP_LEVEL_MODES);
    let help = render(command);
    assert_contains(
        &help,
        &[
            "heap",
            "syscalls",
            "--out",
            "Examples:",
            "Launch and profile a command",
            "Attach to a running process",
            "hotlap analyze",
        ],
    );
    assert_line_width(&help);
}

#[test]
fn hotlap_cpu_help_documents_attach_and_output_flags() {
    let command = Cli::command();
    let help = render_long(subcommand(&command, &["cpu"]));
    assert_contains(
        &help,
        &[
            "Attach to an existing process by PID",
            "--pid",
            "--tid",
            "--threads-of-pid",
            "--out",
            "--json",
            "hotlap-runs/latest",
        ],
    );
    assert_line_width(&help);
}

#[test]
fn hotlap_profile_help_documents_kinds_and_aliases() {
    let command = Cli::command();
    let help = render_long(subcommand(&command, &["profile"]));
    assert_contains(
        &help,
        &[
            "--kind", "cpu", "memory", "heap", "offcpu", "latency", "syscalls", "async",
        ],
    );
    assert_line_width(&help);
}

#[test]
fn hotlap_async_help_explains_os_threads_and_task_scope() {
    let command = Cli::command();
    let help = render_long(subcommand(&command, &["async"]));
    assert_contains(
        &help,
        &[
            "OS worker threads",
            "task",
            "tokio-console",
            "--with-os-threads",
        ],
    );
    assert_line_width(&help);
}

#[test]
fn hotlap_analyze_help_lists_offline_modes() {
    let command = Cli::command();
    let help = render_long(subcommand(&command, &["analyze"]));
    assert_contains(&help, &["top", "search", "syscalls", "summary", "diff"]);
    assert_line_width(&help);
}

#[test]
fn cargo_hotlap_help_describes_every_mode() {
    let command = CargoCli::command();
    let hotlap = subcommand(&command, &["hotlap"]);
    assert_described(&hotlap, &CARGO_MODES);
    let help = render(hotlap);
    assert_contains(
        &help,
        &["heap", "syscalls", "--out", "Examples:", "cargo hotlap cpu"],
    );
    assert_line_width(&help);
}

#[test]
fn cargo_hotlap_cpu_help_documents_output_flags() {
    let command = CargoCli::command();
    let help = render_long(subcommand(&command, &["hotlap", "cpu"]));
    assert_contains(
        &help,
        &["--out", "--json", "--duration-secs", "hotlap-runs/latest"],
    );
    assert_line_width(&help);
}
