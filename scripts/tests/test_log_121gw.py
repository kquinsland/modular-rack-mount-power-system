import unittest

from scripts.log_121gw import frames, reading


class MeterPacketTests(unittest.TestCase):
    # Synthetic well-formed frames for the 10 A input; XOR over all 19 bytes is zero.
    def test_fragmented_stream_recovers_after_bad_checksum(self):
        good = bytes.fromhex("f2 17000000 15 01 2328 00000000 0000 004001 bb")
        buffer = bytearray()
        self.assertEqual(list(frames(buffer, good[:-1] + b"\xff" + good[:1])), [])
        self.assertEqual(list(frames(buffer, good[1:] + good)), [good, good])
        self.assertEqual(reading(good), (21, 1, "ok", "0.9000"))

    def test_scaling_and_display_flags(self):
        p = bytearray(19)
        p[5] = 21
        p[7:9] = (9345).to_bytes(2, "big")
        for index, amps in enumerate(("0.09345", "0.9345", "9.345")):
            p[6] = 0x40 | index
            self.assertEqual(reading(p)[3], "-" + amps)
        for offset, flag in ((17, 4), (16, 16), (15, 16), (15, 32), (6, 128), (16, 1), (17, 16)):
            flagged = p.copy()
            flagged[offset] |= flag
            self.assertEqual(reading(flagged)[3], "")
        p[5] = 20  # AC A
        self.assertEqual(reading(p)[3], "")
