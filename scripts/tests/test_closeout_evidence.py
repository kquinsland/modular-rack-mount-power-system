"""Regression cases for evidence that determines whether the fixture can be packed."""

from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from check_carrier_recovery import first_attach_offer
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

    def test_load_needs_current_at_both_instruments(self):
        row = dict(bw_on=1, bw_mA=4940, km_V=19.9, km_A=4.98)
        self.assertTrue(under_load(row, 4950))
        for change in (dict(bw_on=0), dict(bw_mA=None), dict(km_A=0), dict(km_V=5)):
            self.assertFalse(under_load(row | change, 4950))
