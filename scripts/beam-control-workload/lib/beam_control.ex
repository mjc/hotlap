defmodule BeamControl do
  @moduledoc """
  Deterministic Elixir -> Erlang -> C NIF profiling control workload.
  """

  def run_once(overrides \\ %{}) do
    report = BeamControl.Worker.run(overrides)
    IO.puts(IO.iodata_to_binary(:bench.format_report(report)))
    report
  end
end
