"""Regression cases for evidence that determines whether the fixture can be packed."""

from pathlib import Path
import struct
import sys
import unittest
from unittest.mock import Mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from check_carrier_recovery import Acceptance, first_attach_offer
from check_reva_bench import under_load


class CloseoutEvidence(unittest.TestCase):
    connect = "[1.00s] ** CONNECT **\n"
    five = (
        "[1.01s] RAW[6]: 01 10 2C 91 01 00\n"
        "[1.01s] SOP0: Data(SourceCapabilities) (ID=0, ROLE=Source/Dfp)\n"
    )
    twenty = five.replace("2C 91 01 00", "F4 41 06 00")

    def test_first_offer_and_later_correction(self):
        self.assertEqual(first_attach_offer(self.connect + self.five), "within-policy")
        self.assertEqual(
            first_attach_offer(self.connect + self.twenty + self.five), "out-of-policy"
        )

    def test_missing_first_offer_requires_retest(self):
        for trace in (
            self.five,
            self.connect + self.five.replace("ID=0", "ID=4"),
            self.connect + "[1.0s] SOP0: Control(PsRdy)\n" + self.five,
            self.connect + "** DISCONNECT **\n" + self.five,
        ):
            self.assertEqual(first_attach_offer(trace), "missing")

    def test_bank_witness_failure_stops_module_before_another_write(self):
        probe = Mock()
        probe.reg.side_effect = [[0], [8], [], [1], [8]]
        snapshot = bytearray(48)
        struct.pack_into("<HHH", snapshot, 39, 0, 8, 0x124)
        probe.exchange.return_value = (0, 0, snapshot)
        with self.assertRaisesRegex(RuntimeError, "Protected write verification failed"):
            Acceptance.verify_first_bank_write(probe)
        probe.call.assert_called_once_with("diag", "off")
        self.assertEqual(probe.reg.call_count, 5)

    def test_load_needs_current_at_both_instruments(self):
        row = dict(bw_on=1, bw_mA=4940, km_V=19.9, km_A=4.98)
        self.assertTrue(under_load(row, 4950))
        for change in (dict(bw_on=0), dict(bw_mA=None), dict(km_A=0), dict(km_V=5)):
            self.assertFalse(under_load(row | change, 4950))
