#!/usr/bin/env python3
"""A small reference message gateway: receives what bank-platform POSTs to NOTIFY_URL and sends it as an EMAIL.

    bank-platform  --POST {"channel","to","subject","text"}-->  this gateway  --SMTP-->  your mail provider

It is deliberately tiny and uses only the Python standard library, so you can read all of it. It is a REFERENCE: for
real volume use your mail company's own API behind the same JSON shape.

Settings (environment variables):
  GATEWAY_TOKEN   required. The bearer token bank-platform sends (NOTIFY_TOKEN there). No token, no start.
  SMTP_HOST, SMTP_PORT (default 587), SMTP_USER, SMTP_PASSWORD   your mail account
  MAIL_FROM       the From address, for example "Infinity Rail <no-reply@yourdomain>"
  BIND, PORT      where to listen (default 127.0.0.1:8090). Put it on a private network, never the open internet.

Only channel "email" is handled. Any other channel (for example "sms") gets a clear 422 so nothing is silently lost.
Message text is never written to this gateway's log, because it contains one-time codes."""
import hmac
import json
import os
import smtplib
import ssl
import sys
from email.message import EmailMessage
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MAX_BODY = 16 * 1024


def valid_address(to):
    """A deliberately simple check: one @, no spaces or line breaks (which would let someone inject mail headers)."""
    return (isinstance(to, str) and 3 <= len(to) <= 254 and to.count("@") == 1 and not any(c.isspace() or c in "<>,;\r\n" for c in to)
            and "." in to.split("@")[1])


def clean_line(text):
    """A subject must be one line: line breaks are how mail-header injection works."""
    return str(text).replace("\r", " ").replace("\n", " ")[:200]


def build_message(sender, payload):
    msg = EmailMessage()
    msg["From"] = sender
    msg["To"] = payload["to"]
    msg["Subject"] = clean_line(payload.get("subject", ""))
    msg.set_content(str(payload.get("text", "")))
    return msg


def send_email(msg, config):
    context = ssl.create_default_context()
    with smtplib.SMTP(config["host"], config["port"], timeout=15) as smtp:
        smtp.starttls(context=context)
        if config.get("user"):
            smtp.login(config["user"], config["password"])
        smtp.send_message(msg)


def handle(payload, headers, config, sender=send_email):
    """Returns (status, message). Pure function so it can be tested without a network."""
    given = headers.get("Authorization", "")
    expected = f"Bearer {config['token']}"
    if not hmac.compare_digest(given.encode(), expected.encode()):
        return 401, "bad token"
    if not isinstance(payload, dict):
        return 400, "expected a JSON object"
    if payload.get("channel") != "email":
        return 422, f"channel {payload.get('channel')!r} is not supported by this gateway"
    if not valid_address(payload.get("to")):
        return 422, "invalid recipient address"
    try:
        sender(build_message(config["from"], payload), config)
    except Exception as e:  # report the kind of failure, never the message text
        print(f"send failed: {type(e).__name__}", file=sys.stderr)
        return 502, "the mail server did not accept the message"
    return 200, "sent"


def config_from_env(env=os.environ):
    token = env.get("GATEWAY_TOKEN", "")
    if len(token) < 16:
        raise SystemExit("GATEWAY_TOKEN must be set to a secret of at least 16 characters")
    return {"token": token, "host": env.get("SMTP_HOST", "localhost"), "port": int(env.get("SMTP_PORT", "587")),
            "user": env.get("SMTP_USER"), "password": env.get("SMTP_PASSWORD", ""), "from": env.get("MAIL_FROM", "no-reply@localhost")}


def make_handler(config, sender=send_email):
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers.get("Content-Length") or 0)
            if length > MAX_BODY:
                return self.reply(413, "too large")
            try:
                payload = json.loads(self.rfile.read(length) or b"null")
            except ValueError:
                return self.reply(400, "not JSON")
            self.reply(*handle(payload, self.headers, config, sender))

        def do_GET(self):
            self.reply(200, "ok") if self.path == "/health" else self.reply(404, "not found")

        def reply(self, status, message):
            body = json.dumps({"message": message}).encode()
            self.send_response(status)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):  # the default log line would be harmless, but we keep this process silent
            pass

    return Handler


if __name__ == "__main__":
    cfg = config_from_env()
    server = ThreadingHTTPServer((os.environ.get("BIND", "127.0.0.1"), int(os.environ.get("PORT", "8090"))), make_handler(cfg))
    print(f"notify-gateway listening on {server.server_address[0]}:{server.server_address[1]}", file=sys.stderr)
    server.serve_forever()
