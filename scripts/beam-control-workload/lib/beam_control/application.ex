defmodule BeamControl.Application do
  use Application

  @impl true
  def start(_type, _args) do
    children = [
      BeamControl.Worker
    ]

    opts = [strategy: :one_for_one, name: BeamControl.Supervisor]
    result = Supervisor.start_link(children, opts)

    if System.get_env("BEAM_CONTROL_RUN_ON_BOOT") == "1" do
      _ = BeamControl.run_once()
    end

    result
  end
end
