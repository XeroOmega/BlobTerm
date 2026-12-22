import json
import urllib.error
import urllib.request

import pytest

from conftest import wait_until

EXT = "moz-extension://1234-abcd"


@pytest.fixture
def bridge(qapp):
    from blobterm.ipc_server import BlobTermBridge

    b = BlobTermBridge(port=0)  # any free port
    got = []
    b.payload_received.connect(lambda code, action: got.append((code, action)))
    assert b.start(), b.error
    b.received = got
    yield b
    b.stop()


def call(b, method, path, body=None, headers=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"http://127.0.0.1:{b.port}{path}", data=data, method=method,
                                 headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=5) as r:
            raw = r.read()
            return r.status, (json.loads(raw) if raw else None), r.headers
    except urllib.error.HTTPError as e:
        raw = e.read()
        return e.code, (json.loads(raw) if raw else None), e.headers


SEND_HEADERS = {"Content-Type": "application/json", "X-BlobTerm-Client": "test", "Origin": EXT}


def test_health(bridge):
    assert call(bridge, "GET", "/health")[:2] == (200, {"status": "ok", "app": "BlobTerm"})


def test_send_from_extension(qapp, bridge):
    status, body, headers = call(bridge, "POST", "/send", {"code": "echo hi\nls", "action": "run"}, SEND_HEADERS)
    assert status == 200 and body["action"] == "run"
    assert headers["Access-Control-Allow-Origin"] == EXT
    assert wait_until(qapp, lambda: bridge.received == [("echo hi\nls", "run")], 3)


def test_preflight(bridge):
    status, _, headers = call(bridge, "OPTIONS", "/send", headers={"Origin": EXT})
    assert status == 204 and headers["Access-Control-Allow-Origin"] == EXT
    assert "X-BlobTerm-Client" in headers["Access-Control-Allow-Headers"]


@pytest.mark.parametrize("origin", ["https://evil.example", "null", "http://127.0.0.1:8000"])
def test_web_origins_rejected(qapp, bridge, origin):
    status, _, headers = call(bridge, "OPTIONS", "/send", headers={"Origin": origin})
    assert status == 403 and "Access-Control-Allow-Origin" not in headers
    h = dict(SEND_HEADERS, Origin=origin)
    assert call(bridge, "POST", "/send", {"code": "rm -rf ~", "action": "run"}, h)[0] == 403
    assert call(bridge, "GET", "/health", headers={"Origin": origin})[0] == 403
    qapp.processEvents()
    assert bridge.received == []


def test_dns_rebinding_host_rejected(bridge):
    h = dict(SEND_HEADERS, Host="attacker.example")
    assert call(bridge, "POST", "/send", {"code": "x", "action": "run"}, h)[0] == 403


def test_missing_client_header_rejected(bridge):
    h = {"Content-Type": "text/plain", "Origin": EXT}
    assert call(bridge, "POST", "/send", {"code": "x", "action": "run"}, h)[0] == 403


@pytest.mark.parametrize("payload", [{"code": "x", "action": "delete"}, {"code": "  "}, {"action": "run"}, [1]])
def test_bad_payloads(bridge, payload):
    assert call(bridge, "POST", "/send", payload, SEND_HEADERS)[0] == 400


def test_port_in_use(qapp, bridge):
    from blobterm.ipc_server import BlobTermBridge

    other = BlobTermBridge(port=bridge.port)
    assert other.start() is False and other.error
