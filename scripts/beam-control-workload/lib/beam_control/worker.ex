defmodule BeamControl.Worker do
  use GenServer

  def start_link(opts \\ []) do
    GenServer.start_link(__MODULE__, :ok, Keyword.put_new(opts, :name, __MODULE__))
  end

  def run(overrides \\ %{}) do
    GenServer.call(__MODULE__, {:run, overrides}, 30_000)
  end

  def run_phase(phase, overrides \\ %{}) do
    GenServer.call(__MODULE__, {:run_phase, phase, overrides}, 30_000)
  end

  @impl true
  def init(:ok), do: {:ok, %{completed: 0}}

  @impl true
  def handle_call({:run, overrides}, _from, state) do
    report = :bench.run(overrides)
    {:reply, report, %{state | completed: state.completed + 1}}
  end

  def handle_call({:run_phase, phase, overrides}, _from, state) do
    config = Map.merge(:bench.default_config(), overrides)
    result = :bench.run_phase(phase, config)
    {:reply, result, %{state | completed: state.completed + 1}}
  end
end
