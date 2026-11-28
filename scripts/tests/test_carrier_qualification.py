# /// script
# requires-python = ">=3.11"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "PyYAML>=6,<7", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Offline regression checks for the evidence that allows the bench runner to proceed."""

import json
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import check_carrier_qualification as q


class Gates(unittest.TestCase):
    def test_checkpoint_and_new_reset_required(self):
        for phase, count in (("swap", 16), ("revert", 126)):
            journal = b"\xf0" * 8 + b"\xff" * 8 + bytes(count * 8) + b"\xff" * 8
            self.assertTrue(q.checkpoint(journal, count))
            self.assertFalse(q.checkpoint(journal[:-16] + b"\xff" * 16, count))
            self.assertFalse(q.checkpoint(journal[:-8] + bytes(8), count))
            expired = q.IWDG.to_bytes(4, "little")
            with patch.object(q, "memory", side_effect=[journal, bytes(4), expired]):
                q.witness_reset(Mock(), phase)
            with patch.object(q, "memory", side_effect=[journal, expired]):
                with self.assertRaisesRegex(RuntimeError, "already|still set"):
                    q.witness_reset(Mock(), phase)

    def test_failed_vbus_or_vin_cannot_pass(self):
        high = np.ones(1000)
        drop = np.r_[high, high * 0]
        for vin, vbus, passed in [
            (24 * drop, 20 * drop, True),
            (24 * drop, 20 * np.ones(2000), False),
            (24 * np.ones(2000), 20 * drop, False),
            (0 * drop, 0 * drop, False),
        ]:
            with patch.object(q, "waveform", return_value=(None, vin, vbus)):
                if passed:
                    q.check_drop(Mock(), Mock(), "swap")
                else:
                    with self.assertRaises(RuntimeError):
                        q.check_drop(Mock(), Mock(), "swap")

    def test_stale_sink_voltage_cannot_start_load(self):
        load = Mock()
        load.fields = {101: 2000}
        with patch.object(q.time, "monotonic", side_effect=[0, 17]):
            with self.assertRaisesRegex(RuntimeError, "No measured 20 V"):
                q.start_load(load, None)
        load.switch.assert_not_called()

    def test_connected_scope_must_agree_with_sink_before_loading(self):
        load = Mock()
        load.fields = {}
        load.poll.side_effect = lambda: load.fields.update({101: 2000})
        sc = Mock()
        sc.ask.return_value = "3.3"
        with patch.object(q.time, "monotonic", side_effect=[0, 17]):
            with self.assertRaisesRegex(RuntimeError, "No measured 20 V"):
                q.start_load(load, sc)
        load.switch.assert_not_called()

    def test_wrong_uid_cannot_flash(self):
        with (
            patch.object(q, "memory", return_value=bytes.fromhex(q.BP)),
            patch.object(q, "swd") as swd,
        ):
            with self.assertRaisesRegex(RuntimeError, "expected carrier"):
                q.install_loader(Mock(), Path("fixture"))
            swd.assert_not_called()

    def test_active_journal_cannot_be_overwritten(self):
        with (
            patch.object(
                q, "memory", side_effect=[bytes.fromhex(q.CARRIER), b"\xf0" * 8]
            ),
            patch.object(q, "swd") as swd,
        ):
            with self.assertRaisesRegex(RuntimeError, "journal"):
                q.install_loader(Mock(), Path("fixture"))
            swd.assert_not_called()

    def test_ota_preserves_expired_stage_rejection_and_restores_release(self):
        r = Mock()
        r.kit = Path("recovery")
        r.manifest = {"release": "0.1.29+abcd", "loader": "0.1.1+abcd"}
        r.pd.side_effect = [
            Mock(),
            Mock(stderr="timed out waiting for firmware status"),
            Mock(stdout="state=Idle running=0.1.29 error=None staged=None"),
            Mock(stderr="no staged image (Idle)"),
        ]
        with (
            patch.object(q, "stage") as stage,
            patch.object(q, "activate") as activate,
            patch.object(q, "rejoin") as join,
        ):
            q.ota(r, Path("fixtures"), 32)
            self.assertEqual(
                [c.args[1].name for c in stage.call_args_list],
                ["swap.pdcan", "swap.pdcan", "carrier-rev-a.pdcan"],
            )
            self.assertEqual(activate.call_count, 2)
            self.assertEqual(
                [c.args[1] for c in join.call_args_list], [q.TRIALS["swap"], "0.1.29"]
            )
        r.pd.side_effect = [
            Mock(),
            Mock(stderr="timed out waiting for firmware status"),
            Mock(stdout="state=Staged running=0.1.29 error=None"),
        ]
        with patch.object(q, "stage"), patch.object(q, "activate") as activate:
            with self.assertRaisesRegex(RuntimeError, "receiver state"):
                q.ota(r, Path("fixtures"), 32)
            activate.assert_not_called()

    def test_duplicate_uid_during_rejoin_is_ambiguous(self):
        r = Mock()
        row = json.dumps({"uid": q.CARRIER, "node": None})
        r.pd.return_value.stdout = "\n".join((row, row))
        with self.assertRaisesRegex(RuntimeError, "duplicate"):
            q.rejoin(r, "0.1.29", None, 32, 17)
        r.assign.assert_not_called()


if __name__ == "__main__":
    unittest.main()
