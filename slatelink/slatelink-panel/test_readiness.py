import hmac
import unittest
from unittest.mock import patch
import slatelink_agent as agent


class Readiness(unittest.TestCase):
    nonce = 'ab' * 16

    def sign(self, text):
        return hmac.digest(b'test', text.encode(), 'sha256').hex()

    def test_unknown_and_locked_fail_closed(self):
        proof = self.sign('probe:' + self.nonce)
        for replies, state in [([''], 'locked'), (['2', 'no'], 'locked'),
                               (['2', 'yes', 'yes'], 'locked'),
                               (['2', 'yes', 'no'], 'ready')]:
            with patch.object(agent, '_loginctl', side_effect=replies), \
                    patch.object(agent, 'pc_locked', return_value=False), \
                    patch.object(agent.socket, 'gethostname', return_value='pc'):
                self.assertEqual(agent.readiness('test', self.nonce, proof),
                                 f'{state} pc ' + self.sign(f'{state}:{self.nonce}:pc'))

    def test_bad_proof_does_not_query_session(self):
        with patch.object(agent, '_loginctl') as query:
            for nonce in [self.nonce, '', 'x' * 32]:
                self.assertEqual(agent.readiness('test', nonce, 'bad'), 'ERR unauthorized')
            query.assert_not_called()
