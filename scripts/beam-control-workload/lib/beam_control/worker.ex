defmodule BeamControl.Worker do
  use GenServer

  def start_link(opts \\ []) do
    GenServer.start_link(__MODULE__, :ok, Keyword.put_new(opts, :name, __MODULE__))
  end

  # Calls can include explicitly long benchmark phases. The VM call deadline
  # must exceed the requested work instead of racing it at a fixed 30 seconds.
  def run(overrides \\ %{}, timeout \\ :infinity) do
    GenServer.call(__MODULE__, {:run, overrides}, timeout)
  end

  def run_phase(phase, overrides \\ %{}, timeout \\ :infinity) do
    GenServer.call(__MODULE__, {:run_phase, phase, overrides}, timeout)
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
