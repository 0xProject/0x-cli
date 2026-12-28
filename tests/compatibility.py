"""Compare v0.1.3 and a candidate using only their executable interfaces.

Run: python3 tests/compatibility.py /path/to/v0.1.3/0x target/debug/0x

Use separate Cargo target directories for the two checkouts. Passing the
same binary twice is useful as a control. These cases are wallet-free.
"""

import argparse
import json
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit


def invoke(binary, args, config, response):
    requests = []

    class Handler(BaseHTTPRequestHandler):
        timeout = 3

        def parse_request(self):
            if not super().parse_request():
                return False
            # Record even methods with no handler, such as an unexpected PUT.
            target = urlsplit(self.path)
            requests.append(
                {
                    "method": self.command,
                    "path": target.path,
                    "query": parse_qs(target.query, keep_blank_values=True),
                    "key": self.headers.get("0x-api-key"),
                    "version": self.headers.get("0x-version"),
                    "body": None,
                }
            )
            return True

        def do_GET(self):
            length = int(self.headers.get("Content-Length", 0))
            if length:
                requests[-1]["body"] = self.rfile.read(length)
            payload = json.dumps(response).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_POST = do_GET

        def log_message(self, *args):
            pass

    with tempfile.TemporaryDirectory() as home, HTTPServer(("127.0.0.1", 0), Handler) as api:
        url = f"http://127.0.0.1:{api.server_port}"
        config_dir = Path(home) / ".0x-config"
        config_dir.mkdir()
        (config_dir / "config.toml").write_text(
            f'{config}\n[profiles.mock]\nbase_url = "{url}"\napi_key = "dummy"\n'
        )
        thread = threading.Thread(target=api.serve_forever, kwargs={"poll_interval": 0.01})
        thread.start()
        try:
            result = subprocess.run(
                ["0x", *args],
                executable=binary.resolve(strict=True),
                cwd=home,
                env={
                    "HOME": home,
                    "DO_NOT_TRACK": "1",
                    "NO_COLOR": "1",
                    "NO_PROXY": "127.0.0.1",
                    "HTTP_PROXY": url,
                    "HTTPS_PROXY": url,
                    "ZEROEX_PROFILE": "mock",
                    "ZEROEX_RPC_URL": url,
                },
                stdin=subprocess.DEVNULL,
                capture_output=True,
                timeout=10,
            )
        finally:
            api.shutdown()
            thread.join()
        # Parse in the test thread so malformed JSON fails the test directly.
        for request in requests:
            if request["body"] is not None:
                request["body"] = json.loads(request["body"])
        return result, requests


class Compatibility(unittest.TestCase):
    maxDiff = None

    def assert_json_equal(self, actual, expected):
        # Python considers True == 1. JSON consumers distinguish the two.
        self.assertEqual(
            json.dumps(actual, sort_keys=True, indent=2),
            json.dumps(expected, sort_keys=True, indent=2),
        )

    def pair(self, args, *, config="", exit_code=0, request=None, response=None):
        baseline, old_calls = invoke(binaries.baseline, args, config, response)
        candidate, new_calls = invoke(binaries.candidate, args, config, response)
        self.assert_json_equal(old_calls, [request] if request else [])
        self.assert_json_equal(new_calls, old_calls)
        self.assertEqual(baseline.returncode, exit_code, baseline.stderr)
        self.assertEqual(candidate.returncode, baseline.returncode, candidate.stderr)
        self.assertEqual(candidate.stderr, baseline.stderr)
        return baseline, candidate

    def api_pair(self, args, *, request, response):
        expected = {"key": "dummy", "version": "v2", "query": {}, "body": None, **request}
        results = self.pair(
            [*args, "--quiet", "-o", "json-envelope"], request=expected, response=response
        )
        envelopes = []
        for result in results:
            data = json.loads(result.stdout)
            self.assertEqual(data["version"], "1")
            self.assertEqual(data["exit_code"], result.returncode)
            duration = data.pop("duration_ms")
            self.assertIs(type(duration), int)
            self.assertGreaterEqual(duration, 0)
            self.assertRegex(
                data.pop("timestamp"), r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|\+00:00)$"
            )
            envelopes.append(data)
        return envelopes

    def test_chains(self):
        baseline, candidate = self.pair(["chains", "-o", "json"])
        self.assert_json_equal(json.loads(candidate.stdout), json.loads(baseline.stdout))

    def test_saved_chain_does_not_satisfy_required_flag(self):
        baseline, candidate = self.pair(
            [
                "price",
                "--sell",
                "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913",
                "--buy",
                "0x4200000000000000000000000000000000000006",
                "--amount",
                "1000000",
                "-o",
                "json-envelope",
            ],
            exit_code=2,
            config='[defaults]\nchain = "base"\nslippage_bps = 50\napproval_type = "exact"\n',
        )
        self.assertIn(b"--chain", baseline.stderr)
        self.assertEqual(baseline.stdout, b"")
        self.assertEqual(candidate.stdout, b"")

    def test_solana_price(self):
        sell = "So11111111111111111111111111111111111111112"
        buy = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
        old, new = self.api_pair(
            ["price", "--chain", "solana", "--sell", sell, "--buy", buy, "--amount", "1000000000"],
            request={
                "method": "POST",
                "path": "/solana/swap-instructions",
                "body": {
                    "token_in": sell,
                    "token_out": buy,
                    "taker": "11111111111111111111111111111112",
                    "amount_in": 1000000000,
                    "slippage_bps": 100,
                },
            },
            response={
                "amount_out": 100000000,
                "min_amount_out": 99000000,
                "instructions": [],
                "address_lookup_tables": [],
                "zid": "test-solana-price",
            },
        )
        # Characterise the release bug: the estimate also appears as the minimum.
        self.assertEqual(old["data"]["min_buy_amount"]["raw"], "100000000")
        self.assert_json_equal(new, old)

    def test_refund_pending_stops_legacy_poll(self):
        tx = "0x" + "11" * 32
        old, new = self.api_pair(
            ["status", tx, "--type", "cross-chain", "--chain", "base", "--poll"],
            request={
                "method": "GET",
                "path": "/cross-chain/status",
                "query": {"originChain": ["8453"], "originTxHash": [tx]},
            },
            response={
                "status": "bridge_failed",
                "bridge": "relay",
                "transactions": [{"chainId": 8453, "txHash": tx}],
                "failure": {
                    "status": "refund_pending",
                    "reason": "slippage",
                    "transactions": [],
                    "recovery": None,
                },
                "zid": "test-refund-pending",
            },
        )
        self.assertIs(old["data"]["terminal"], True)
        self.assertIs(old["data"]["successful"], False)
        # PR #10 on main adds this exact detail to v0.1.3's failed-bridge
        # response. Allow either shape, including for a tag-vs-tag control.
        if "failure" in new["data"]:
            old["data"].update(
                failure={"status": "refund_pending", "reason": "slippage", "transactions": []},
                failure_reason="slippage",
                status_detail="Bridge transfer failed - refund is pending",
            )
        self.assert_json_equal(new, old)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    binaries = parser.parse_args()
    unittest.main(argv=[__file__], verbosity=2)
