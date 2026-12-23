#!/usr/bin/env python3
"""Exercise the fresh-install command sequence without accessing a cluster."""
from contextlib import redirect_stderr
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import enterprise_helm_install as install


class DeployTest(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.phase = "management"
        self.version = install.version()
        self.traffic = "closed"
        self.failed = None
        self.status = "deployed"
        self.unexpected_endpoint = False
        self.args = ["--context", "kind-fixture", "-n", "site"]

    def run_command(self, args, **kwargs):
        self.calls.append(args)
        self.assertIn("kind-fixture", args)
        self.assertIn("site", args)
        if self.failed and self.failed in args:
            raise subprocess.CalledProcessError(1, args)
        data = {}
        if "list" in args:
            data = [{"name": "hiroute", "chart": "hiroute-" + self.version, "status": self.status}]
        elif "values" in args:
            data = {"phase": self.phase, "management": {"paused": False}}
        elif "service" in args:
            data = {"spec": {"selector": {"hiroute.io/traffic": self.traffic}}}
        elif "endpointslices" in args:
            endpoints = [{"conditions": {"ready": True}}] if self.traffic == "accepted" or self.unexpected_endpoint else []
            data = {"items": [{"endpoints": endpoints}]}
        elif "phase=serving" in args and "upgrade" in args:
            self.traffic = "accepted"
        return subprocess.CompletedProcess(args, 0, json.dumps(data))

    def invoke(self, *args):
        with patch.object(subprocess, "run", side_effect=self.run_command):
            install.main(self.args + list(args))

    def writes(self):
        return [c for c in self.calls if "install" in c or "upgrade" in c]

    def test_install_stops_at_management(self):
        self.invoke("install", "-f", "pg.yaml", "-f", "site.yaml")
        database, job, management = self.writes()
        self.assertIn("template", self.calls[0])
        self.assertIn("install", database)
        self.assertIn("phase=database", database)
        self.assertLess(database.index(str(Path("pg.yaml"))), database.index("site.yaml"))
        self.assertIn("--wait", database)
        self.assertIn("bootstrap.enabled=true", job)
        self.assertIn("--wait-for-jobs", job)
        self.assertIn("phase=management", management)
        self.assertIn("bootstrap.enabled=false", management)
        self.assertTrue(all("--reuse-values" in cmd for cmd in (job, management)))
        self.assertFalse(any("phase=serving" in cmd for cmd in self.writes()))

    def test_real_helm_preflight_before_any_cluster_write(self):
        # Run the actual preflight command, intercept every subsequent operation.
        real = subprocess.run

        def check(args, **kwargs):
            if "template" in args:
                self.assertIn("--is-upgrade", args)
                self.assertIn("phase=serving", args)
                return real(args, **kwargs)
            return self.run_command(args, **kwargs)

        with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, "run", side_effect=check):
            site = Path(tmp) / "site.yaml"
            site.write_text("gateway: {image: example.invalid/gateway:fixture}\n"
                            "management: {image: example.invalid/management:fixture}\n")
            examples = install.CHART / "examples"
            for mode in ["bundled", "external"]:
                self.calls.clear()
                install.main(self.args + ["install", "-f", str(examples / (mode + ".yaml")),
                                          "-f", str(examples / "workloads.yaml"), "-f", str(site)])
                self.assertEqual(len(self.writes()), 3)

    def test_rejects_missing_acceptance_or_one_shot_input_before_any_call(self):
        for args in (["serve"], ["install", "-f", "-"]):
            with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
                self.invoke(*args)
        self.assertFalse(self.calls)

    def test_failed_release_or_existing_endpoint_blocks_promotion(self):
        self.phase = "gateway"
        for self.status, self.unexpected_endpoint in [("failed", False), ("deployed", True)]:
            self.calls.clear()
            with self.assertRaises(SystemExit):
                self.invoke("serve", "--accepted")
            self.assertFalse(self.writes())

    def test_failure_stops_before_next_stage(self):
        for failure, count in [("template", 0), ("install", 1), ("--wait-for-jobs", 2)]:
            self.calls.clear()
            self.failed = failure
            with self.assertRaises(subprocess.CalledProcessError):
                self.invoke("install", "-f", "site.yaml")
            self.assertEqual(len(self.writes()), count)

    def test_gateway_stays_closed_and_can_only_follow_management(self):
        self.invoke("gateway")
        self.assertIn("phase=gateway", self.writes()[0])
        self.assertIn("endpointslices", self.calls[-1])
        self.calls.clear()
        self.phase = "serving"
        with self.assertRaises(SystemExit):
            self.invoke("gateway")
        self.assertFalse(self.writes())

    def test_serve_checks_release_and_readiness_before_opening(self):
        self.phase = "gateway"
        self.invoke("serve", "--accepted")
        self.assertIn("phase=serving", self.writes()[0])
        self.assertTrue(any("deployment/hiroute-gateway" in c
                            for c in self.calls[:self.calls.index(self.writes()[0])]))
        self.assertIn("endpointslices", self.calls[-1])

    def test_no_bypass_on_wrong_phase_version_or_open_endpoint(self):
        for phase, version, traffic in [
            ("management", install.version(), "closed"),
            ("gateway", "0.1.0", "closed"),
            ("gateway", install.version(), "accepted"),
        ]:
            self.calls.clear()
            self.phase, self.version, self.traffic = phase, version, traffic
            with self.assertRaises(SystemExit):
                self.invoke("serve", "--accepted")
            self.assertFalse(self.writes())

    def test_rollout_failure_prevents_opening(self):
        self.phase = "gateway"
        self.failed = "deployment/hiroute-gateway"
        with self.assertRaises(subprocess.CalledProcessError):
            self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())


if __name__ == "__main__":
    unittest.main()
