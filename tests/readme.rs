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
