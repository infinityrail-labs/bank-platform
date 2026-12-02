import json
import threading
import unittest
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer

import gateway

CONFIG = {"token": "t" * 20, "host": "x", "port": 587, "user": None, "password": "", "from": "Bank <no-reply@example.com>"}
GOOD = {"channel": "email", "to": "ramu@example.com", "subject": "Your code", "text": "Your code is 123456"}
AUTH = {"Authorization": "Bearer " + "t" * 20}


class Rules(unittest.TestCase):
    def test_a_good_message_is_sent_once_with_the_right_fields(self):
        sent = []
        status, _ = gateway.handle(GOOD, AUTH, CONFIG, sender=lambda msg, cfg: sent.append(msg))
        self.assertEqual(status, 200)
        self.assertEqual(len(sent), 1)
        self.assertEqual(sent[0]["To"], "ramu@example.com")
        self.assertEqual(sent[0]["From"], CONFIG["from"])
        self.assertIn("123456", sent[0].get_content())

    def test_wrong_or_missing_token_sends_nothing(self):
        sent = []
        for headers in ({}, {"Authorization": "Bearer nope"}, {"Authorization": "t" * 20}):
            self.assertEqual(gateway.handle(GOOD, headers, CONFIG, sender=lambda m, c: sent.append(m))[0], 401)
        self.assertEqual(sent, [])

    def test_other_channels_are_refused_clearly(self):
        status, message = gateway.handle({**GOOD, "channel": "sms"}, AUTH, CONFIG, sender=lambda m, c: None)
        self.assertEqual(status, 422)
        self.assertIn("sms", message)

    def test_bad_addresses_and_header_injection_are_refused(self):
        for to in ["", "nobody", "a@b", "a b@c.com", "a@b.com\r\nBcc: x@y.com", "a@b.com,c@d.com", None, 5]:
            self.assertEqual(gateway.handle({**GOOD, "to": to}, AUTH, CONFIG, sender=lambda m, c: None)[0], 422, to)

    def test_a_subject_cannot_carry_extra_headers(self):
        sent = []
        gateway.handle({**GOOD, "subject": "Hi\r\nBcc: evil@example.com"}, AUTH, CONFIG, sender=lambda m, c: sent.append(m))
        self.assertIsNone(sent[0]["Bcc"])
        self.assertNotIn("\n", sent[0]["Subject"])

    def test_a_mail_server_failure_is_a_502_and_hides_the_text(self):
        def boom(msg, cfg):
            raise OSError("connection refused: " + msg.get_content())
        status, message = gateway.handle(GOOD, AUTH, CONFIG, sender=boom)
        self.assertEqual(status, 502)
        self.assertNotIn("123456", message)

    def test_it_refuses_to_start_without_a_strong_token(self):
        with self.assertRaises(SystemExit):
            gateway.config_from_env({"GATEWAY_TOKEN": "short"})
        self.assertEqual(gateway.config_from_env({"GATEWAY_TOKEN": "x" * 16})["port"], 587)


class OverHttp(unittest.TestCase):
    def test_the_real_server_answers_the_way_bank_platform_expects(self):
        sent = []
        server = ThreadingHTTPServer(("127.0.0.1", 0), gateway.make_handler(CONFIG, sender=lambda m, c: sent.append(m)))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        url = f"http://127.0.0.1:{server.server_address[1]}/"
        try:
            request = urllib.request.Request(url, data=json.dumps(GOOD).encode(), headers={**AUTH, "content-type": "application/json"})
            self.assertEqual(urllib.request.urlopen(request).status, 200)
            self.assertEqual(len(sent), 1)
            bad = urllib.request.Request(url, data=b"{not json", headers=AUTH)
            with self.assertRaises(urllib.error.HTTPError) as caught:
                urllib.request.urlopen(bad)
            self.assertEqual(caught.exception.code, 400)
        finally:
            server.shutdown()


if __name__ == "__main__":
    unittest.main()
