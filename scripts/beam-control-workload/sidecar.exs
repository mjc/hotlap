# Explicit control workload only. No application is loaded into an existing VM.
[ebin, output] = System.argv()
true = Code.prepend_path(ebin)
{:ok, handle} = :hotlap_beam.start(output, %{enable_msacc: true, max_procs: 256})

try do
  :ok = :hotlap_beam.snapshot(handle)
  BeamControl.run_once()
  :ok = :hotlap_beam.snapshot(handle)
after
  case :hotlap_beam.stop(handle) do
    {:ok, _summary} -> :ok
    {:error, reason} -> IO.warn("BEAM exporter failed with #{inspect(reason)}")
  end
end
