import importlib.util
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPT = Path(__file__).with_name("control_matrix.py")
spec = importlib.util.spec_from_file_location("control_matrix", SCRIPT)
cm = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cm)

class MatrixTests(unittest.TestCase):
    def test_checksum_requires_exact_integer_and_all_phases(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "stdout.log"
            rows = [{"type": "phase", "phase": phase} for phase in cm.PHASES]
            rows.append({"type": "run_end", "total_checksum": cm.EXPECTED_CHECKSUM})
            path.write_text("\n".join(json.dumps(r) for r in rows))
            self.assertEqual(cm.checksum_from(path), (cm.EXPECTED_CHECKSUM, cm.EXPECTED_PHASES))
            rows[2] = rows[1]
            path.write_text("\n".join(json.dumps(r) for r in rows))
            self.assertIsNone(cm.checksum_from(path)[0])
            path.write_text(json.dumps({"type": "run_end", "total_checksum": str(cm.EXPECTED_CHECKSUM)}))
            self.assertEqual(cm.checksum_from(path)[0], None)

    def test_join_requires_capture_and_completed_export(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            export = root / "runtime.jsonl"
            export.write_text("{}\n")
            beam = root / "beam"
            beam.mkdir()
            self.assertFalse(cm.sidecar_evidence(root, export)["joined"])
            capture = beam / "capture.json"
            capture.write_text(json.dumps({"record_target": "beam_sidecar"}))
            for count, footer, expected in [(1, None, False), (0, True, False), (1, True, True)]:
                summary = {"process_records": count, "dropped_procs": 0, "has_footer": footer}
                (beam / "summary.json").write_text(json.dumps(summary))
                self.assertIs(cm.sidecar_evidence(root, export)["joined"], expected)
            capture.write_text(json.dumps({"record_target": "native"}))
            self.assertFalse(cm.sidecar_evidence(root, export)["joined"])

    def test_interrupt_terminates_process_group_and_records_cancel(self):
        class Child:
            pid = 123
            def __init__(self):
                self.exited = False
                self.calls = 0
            def poll(self):
                return -15 if self.exited else None
            def wait(self, timeout=None):
                self.calls += 1
                if self.calls == 1:
                    raise KeyboardInterrupt
                self.exited = True
                return -15
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "run.log"
            with patch.object(cm.subprocess, "Popen", return_value=Child()), patch.object(
                cm.os, "killpg", side_effect=[None, ProcessLookupError]
            ) as kill:
                with log.open("w") as stream:
                    result = cm.run_one("mock", ["mock"], Path(tmp), stream)
            self.assertTrue(result["cancelled"])
            self.assertFalse(result["timed_out"])
            self.assertEqual(result["workload_status"], 130)
            self.assertEqual(kill.call_args_list[0].args, (123, cm.signal.SIGTERM))

    def test_timeout_kills_surviving_descendants_after_leader_exits(self):
        class LeaderExitsChild:
            pid = 456
            def __init__(self):
                self.calls = 0
                self.exited = False
            def poll(self):
                return 0 if self.exited else None
            def wait(self, timeout=None):
                self.calls += 1
                if self.calls == 1:
                    raise cm.subprocess.TimeoutExpired(["mock"], timeout)
                self.exited = True
                return 0
        orig_stop = cm._stop_group
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "run.log"
            with patch.object(cm.subprocess, "Popen", return_value=LeaderExitsChild()), patch.object(
                cm.os, "killpg"
            ) as kill, patch.object(
                cm, "_stop_group", side_effect=lambda proc: orig_stop(proc, grace_seconds=0.05)
            ):
                with log.open("w") as stream:
                    result = cm.run_one("mock", ["mock"], Path(tmp), stream, timeout_seconds=0.1)
            self.assertTrue(result["timed_out"])
            self.assertEqual(result["workload_status"], 124)
            self.assertEqual(kill.call_args_list[0].args, (456, cm.signal.SIGTERM))
            self.assertEqual(kill.call_args_list[-1].args, (456, cm.signal.SIGKILL))

    def test_timeout_and_missing_process_group_are_handled(self):
        class HangingChild:
            pid = 456
            def __init__(self):
                self.calls = 0
                self.exited = False
            def poll(self):
                return -15 if self.exited else None
            def wait(self, timeout=None):
                self.calls += 1
                if self.calls == 1:
                    raise cm.subprocess.TimeoutExpired(["mock"], timeout)
                self.exited = True
                return -15
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "run.log"
            with patch.object(cm.subprocess, "Popen", return_value=HangingChild()), patch.object(
                cm.os, "killpg", side_effect=ProcessLookupError
            ):
                with log.open("w") as stream:
                    result = cm.run_one("mock", ["mock"], Path(tmp), stream, timeout_seconds=0.1)
            self.assertTrue(result["timed_out"])
            self.assertFalse(result["cancelled"])
            self.assertEqual(result["workload_status"], 124)

if __name__ == "__main__":
    unittest.main()
