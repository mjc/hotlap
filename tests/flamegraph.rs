use hotlap::flamegraph::analysis::parse_flamegraph;
use hotlap::flamegraph::{
    BuiltinFlamegraphRenderer, FlamegraphRenderer, FlamegraphRequest, InfernoFlamegraphRenderer,
};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};

#[test]
fn builtin_renderer_writes_analyzable_interactive_svg() {
    let root = tempfile::tempdir().expect("tempdir");
    let output = root.path().join("flamegraph.svg");
    let result = BuiltinFlamegraphRenderer
        .render(&FlamegraphRequest {
            title: "CPU profile".to_string(),
            folded_stacks: "app;work 70\napp;__x64_sys_read 30\n".to_string(),
            output: output.clone(),
        })
        .expect("builtin render");
    assert_eq!(result.stderr, [] as [u8; 0]);

    let svg = std::fs::read_to_string(&output).expect("read svg");
    assert!(svg.contains("<text id=\"title\""));
    assert!(svg.contains("CPU profile"));
    assert!(svg.contains("id=\"unzoom\""));
    assert!(svg.contains("id=\"search\""));

    let profile = parse_flamegraph(&svg).expect("parse rendered svg");
    assert_eq!(profile.total_samples, 100);
    assert_eq!(profile.any_syscall_samples, 30);

    let html = std::fs::read_to_string(root.path().join("flamegraph.html")).expect("read html");
    assert!(html.contains(r#"<object data="flamegraph.svg" type="image/svg+xml""#));
    assert!(html.contains("<title>CPU profile</title>"));
    assert!(html.contains("prefers-color-scheme: dark"));
}

#[test]
fn companion_html_escapes_title_and_percent_encodes_svg_filename() {
    let root = tempfile::tempdir().expect("tempdir");
    let output = root.path().join("cpu #1 profile.svg");
    BuiltinFlamegraphRenderer
        .render(&FlamegraphRequest {
            title: "CPU <main> & io".to_string(),
            folded_stacks: "app;work 10\n".to_string(),
            output: output.clone(),
        })
        .expect("render");
    let html = std::fs::read_to_string(root.path().join("cpu #1 profile.html")).expect("html");
    assert!(html.contains(r#"data="cpu%20%231%20profile.svg""#));
    assert!(html.contains("<title>CPU &lt;main&gt; &amp; io</title>"));
}

#[test]
fn builtin_renderer_rejects_empty_folded_input_without_writing_output() {
    let root = tempfile::tempdir().expect("tempdir");
    let output = root.path().join("flamegraph.svg");
    let error = BuiltinFlamegraphRenderer
        .render(&FlamegraphRequest {
            title: "CPU profile".to_string(),
            folded_stacks: "# comment only\n\n".to_string(),
            output: output.clone(),
        })
        .expect_err("empty folded stacks should fail");
    assert!(error.to_string().contains("No stack counts found"));
    assert!(!output.exists());
    assert!(!root.path().join("flamegraph.html").exists());
}

#[test]
fn inferno_renderer_rejects_nonzero_exit_status() {
    let root = tempfile::tempdir().expect("tempdir");
    let runner = FailingRunner;
    let renderer = InfernoFlamegraphRenderer::new(&runner);

    let error = renderer
        .render(&FlamegraphRequest {
            title: "CPU profile".to_string(),
            folded_stacks: "app;work 1\n".to_string(),
            output: root.path().join("flamegraph.svg"),
        })
        .expect_err("nonzero inferno should fail");

    assert!(
        error
            .to_string()
            .contains("inferno-flamegraph exited with Some(42)")
    );
    assert!(error.to_string().contains("bad folded stack"));
    assert!(!root.path().join("flamegraph.svg").exists());
}

struct FailingRunner;

impl CommandRunner for FailingRunner {
    fn run(&self, _command: &CommandSpec) -> std::io::Result<CommandOutput> {
        Ok(CommandOutput {
            status_code: Some(42),
            stdout: b"<svg>partial</svg>\n".to_vec(),
            stderr: b"bad folded stack".to_vec(),
        })
    }
}
