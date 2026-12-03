import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("phoenix_trace_summary", Path(__file__).resolve().parents[1] / "phoenix_trace_summary.py")
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class TraceSummaryTests(unittest.TestCase):
    def test_observations_and_grouped_com_failures(self):
        activation = "[com-activate] clsid={ABC} iid={DEF} context=0x4 outer=0x0\n"
        failure = "[service-leave] result=Ok(()) rax=0x80040154\n"
        report = module.summarize([activation, failure, activation, failure,
            "trace graphics backend=none frames=0 last_draws=0 width=0 height=0\n",
            "trace stage=exit entry_steps=123 exit=ProcessExit(3)\n"])
        self.assertEqual(report["com_activations"], [{"clsid": "abc", "iid": "def", "context": "0x4", "hresult": "0x80040154", "count": 2}])
        self.assertEqual(report["entry_steps"], 123)
        self.assertEqual(report["graphics"]["frames"], 0)
        self.assertIsNone(report["runtime_initialized"])
        self.assertIsNone(report["presented_frames"])

    def test_missing_and_interrupted_return_are_unknown(self):
        report = module.summarize(["[com-activate] clsid={a} iid={b} context=0x5\n",
                                   "[service-enter] symbol=other\n",
                                   "[service-leave] result=Ok(()) rax=0x0\n"])
        self.assertEqual(report["com_activations"], [])
        self.assertIsNone(report["entry_steps"])
        self.assertIsNone(report["graphics"])

    def test_group_limit_is_explicit(self):
        lines = []
        for i in range(module.MAX_GROUPS + 1):
            lines.extend([f"[com-activate] clsid={{{i}}} iid={{b}} context=0x4\n",
                          "[service-leave] result=Ok(()) rax=0x0\n"])
        report = module.summarize(lines)
        self.assertEqual(len(report["com_activations"]), module.MAX_GROUPS)
        self.assertTrue(report["com_groups_truncated"])


if __name__ == "__main__":
    unittest.main()
