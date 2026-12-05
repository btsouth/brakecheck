import unittest
from billing.refunds import approve_refund

class RefundTests(unittest.TestCase):
    def test_approves_small_refund(self):
        self.assertTrue(approve_refund(500, "admin"))
