defmodule BeamControl.MixProject do
  use Mix.Project

  def project do
    [
      app: :beam_control,
      version: "0.1.0",
      elixir: "~> 1.18",
      start_permanent: Mix.env() == :prod,
      compilers: [:nif] ++ Mix.compilers(),
      erlc_paths: ["src"],
      deps: [],
      releases: [
        my_app: [
          applications: [beam_control: :permanent],
          include_executables_for: [:unix]
        ]
      ]
    ]
  end

  def application do
    [
      extra_applications: [:logger],
      mod: {BeamControl.Application, []}
    ]
  end
end

defmodule Mix.Tasks.Compile.Nif do
  use Mix.Task.Compiler

  @impl true
  def run(_args) do
    if System.get_env("BEAM_CONTROL_SKIP_NIF") == "1" do
      {:noop, []}
    else
      {output, status} = System.cmd("make", ["nif"], stderr_to_stdout: true)

      if status == 0 do
        # A clean checkout has no priv/ when Mix first builds the app structure.
        Mix.Project.build_structure()
        {:ok, []}
      else
        Mix.raise("failed to build beam_control_nif:\n#{output}")
      end
    end
  end
end
