import unittest
from report import business, loss
from run import plans


class ValidationTests(unittest.TestCase):
    def test_matrix(self):
        self.assertEqual(len(set(plans["full"])),18)

    def test_missing_cases(self):
        with self.assertRaises(ValueError):
            list(business("FINISHED","forward","loss5"))
        with self.assertRaises(ValueError):
            list(loss("TEST 0","loss","1"))

    def test_wrong_injection(self):
        with self.assertRaisesRegex(ValueError,"netem"):
            list(business("CASE Zstd true\nqdisc netem delay 5ms\n"+
                          "CASE Zstd false\n","forward","loss5"))

    def test_rejected_transfer(self):
        block = ("CASE Zstd true\n" + "qdisc netem loss 5%\n"*2 +
                 "udp_fec_repair_packets_rx{} 1\n"*2 +
                 "BULK solo h3 1 2 0 timeout\nCASE Zstd false\n")
        with self.assertRaisesRegex(ValueError,"timeout"):
            list(business(block,"forward","loss5"))
