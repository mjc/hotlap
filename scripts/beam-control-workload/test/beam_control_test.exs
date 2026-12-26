defmodule BeamControlTest do
  use ExUnit.Case, async: false

  test "GenServer runs deterministic baseline phases with matching checksums" do
    first = BeamControl.Worker.run()
    second = BeamControl.Worker.run()

    assert first.seed == second.seed
    assert first.target.schedulers_online >= 1
    assert first.target.dirty_cpu_schedulers_online >= 1
    assert first.target.dirty_io_schedulers >= 1

    [run_a] = first.runs
    [run_b] = second.runs
    assert run_a.total_checksum == run_b.total_checksum
    assert length(run_a.phases) == 8

    for {a, b} <- Enum.zip(run_a.phases, run_b.phases) do
      assert a.phase == b.phase
      assert a.work_count == b.work_count
      assert a.checksum == b.checksum
      assert a.end_ns >= a.start_ns
    end
  end

  test "noop and shifted variants differ cleanly from baseline" do
    [baseline] = BeamControl.Worker.run(%{phases: [:cpu, :normal_nif, :dirty_cpu]}).runs
    [noop] =
      BeamControl.Worker.run(%{variant: :noop, phases: [:cpu, :normal_nif, :dirty_cpu]}).runs
    [shifted] =
      BeamControl.Worker.run(%{variant: :shifted, phases: [:cpu]}).runs

    assert Enum.all?(noop.phases, &(&1.work_count == 0))
    assert noop.total_checksum != baseline.total_checksum

    [base_cpu | _] = baseline.phases
    [shifted_cpu] = shifted.phases
    assert shifted_cpu.work_count == base_cpu.work_count
    assert shifted_cpu.checksum != base_cpu.checksum
  end

  test "NIF exports expected C symbols and dirty flags" do
    so_path = Path.join([:code.priv_dir(:beam_control), "beam_control_nif.so"])
    assert File.regular?(so_path)

    if nm = System.find_executable("nm") do
      {global_out, 0} = System.cmd(nm, ["-g", so_path])
      assert global_out =~ "nif_init"

      {all_out, 0} = System.cmd(nm, [so_path])
      assert all_out =~ "beam_control_nif_normal_step"
      assert all_out =~ "beam_control_nif_dirty_cpu"
      assert all_out =~ "beam_control_nif_dirty_io_sleep"
      assert all_out =~ "beam_control_nif_noop"
    end
  end

  test "missing NIF fails with bounded nif_not_loaded error" do
    erl = System.find_executable("erl")
    assert erl

    {out, status} =
      System.cmd(
        erl,
        [
          "-noshell",
          "-pa",
          Path.join(Path.dirname(:code.which(:beam_control_nif)), "."),
          "-eval",
          "try beam_control_nif:normal_step(1, 1), halt(2) catch error:undef -> halt(0); error:nif_not_loaded -> halt(0) end."
        ],
        env: [{"BEAM_CONTROL_SKIP_NIF", "1"}],
        stderr_to_stdout: true
      )

    assert status == 0, "expected bounded failure, got #{status}: #{out}"
  end

  test "mailbox and receive controls leave no orphan worker processes" do
    before = Process.list() |> MapSet.new()
    mailbox = BeamControl.Worker.run_phase(:mailbox, %{mailbox_count: 100})
    assert mailbox.work_count == 100
    assert mailbox.extra.observed_queue_len >= 1

    recv = BeamControl.Worker.run_phase(:receive, %{receive_ms: 15})
    assert recv.work_count == 15
    assert recv.extra.elapsed_ms >= 10

    Process.sleep(10)
    after_pids = Process.list() |> MapSet.new()
    assert MapSet.difference(after_pids, before) == MapSet.new()
  end

  test "worker accepts an explicit call deadline for receive phases" do
    report = BeamControl.Worker.run_phase(:receive, %{receive_ms: 100}, 1_000)
    assert report.work_count == 100
    assert report.extra.elapsed_ms >= 90
  end
end
