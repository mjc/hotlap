use std::path::PathBuf;

use crate::backends::BackendResult;
use crate::process::{CommandRunner, CommandSpec};
use crate::tools::{INFERNO_FLAMEGRAPH, ToolSpec};

pub mod analysis;
mod layout;
pub mod render;
mod style;
mod viewer;

pub const INFERNO_DEFAULT_TITLE: &str = "Flame Graph";

#[must_use]
pub fn build_inferno_flamegraph_command(title: &str) -> CommandSpec {
    CommandSpec::new("inferno-flamegraph").args([
        "--title".to_string(),
        title.to_string(),
        "-".to_string(),
    ])
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FlamegraphRequest {
    pub title: String,
    pub folded_stacks: String,
    pub output: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MultiLaneFlamegraphRequest {
    pub title: String,
    pub subtitle: Option<String>,
    pub lanes: Vec<render::FlamegraphLane>,
    pub output: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FlamegraphRenderResult {
    pub stderr: Vec<u8>,
}

pub trait FlamegraphRenderer {
    fn tool_specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    /// Renders folded stacks to an SVG artifact.
    ///
    /// # Errors
    ///
    /// Returns an error when the renderer process or output write fails.
    fn render(&self, request: &FlamegraphRequest) -> BackendResult<FlamegraphRenderResult>;
}

/// Renders folded stacks to SVG in process using Hot Lap's native renderer.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinFlamegraphRenderer;

impl BuiltinFlamegraphRenderer {
    /// Renders one or more independent flamegraph lanes (with separate units and
    /// zoom scales) into a single interactive SVG artifact.
    ///
    /// # Errors
    ///
    /// Returns an error when no lane contains valid stacks or writing fails.
    pub fn render_lanes(
        &self,
        request: &MultiLaneFlamegraphRequest,
    ) -> BackendResult<FlamegraphRenderResult> {
        let options = render::RenderOptions {
            title: request.title.clone(),
            subtitle: request.subtitle.clone(),
            ..render::RenderOptions::default()
        };
        let mut svg = Vec::new();
        render::render_multi_lane_flamegraph(&options, &request.lanes, &mut svg)?;
        std::fs::write(&request.output, svg)?;
        Ok(FlamegraphRenderResult { stderr: Vec::new() })
    }
}

impl FlamegraphRenderer for BuiltinFlamegraphRenderer {
    fn render(&self, request: &FlamegraphRequest) -> BackendResult<FlamegraphRenderResult> {
        let options = render::RenderOptions {
            title: request.title.clone(),
            ..render::RenderOptions::default()
        };
        let mut svg = Vec::new();
        render::render_flamegraph_from_str(&options, &request.folded_stacks, &mut svg)?;
        std::fs::write(&request.output, svg)?;
        Ok(FlamegraphRenderResult { stderr: Vec::new() })
    }
}

pub struct InfernoFlamegraphRenderer<'a, R> {
    runner: &'a R,
}

impl<'a, R> InfernoFlamegraphRenderer<'a, R> {
    #[must_use]
    pub fn new(runner: &'a R) -> Self {
        Self { runner }
    }
}

impl<R> FlamegraphRenderer for InfernoFlamegraphRenderer<'_, R>
where
    R: CommandRunner,
{
    fn tool_specs(&self) -> Vec<ToolSpec> {
        vec![INFERNO_FLAMEGRAPH]
    }

    fn render(&self, request: &FlamegraphRequest) -> BackendResult<FlamegraphRenderResult> {
        let command = build_inferno_flamegraph_command(&request.title)
            .stdin(request.folded_stacks.as_bytes().to_vec());
        let output = self.runner.run(&command)?;
        if output.status_code != Some(0) {
            return Err(format!(
                "inferno-flamegraph exited with {:?}: {}",
                output.status_code,
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        std::fs::write(&request.output, &output.stdout)?;
        Ok(FlamegraphRenderResult {
            stderr: output.stderr,
        })
    }
}
