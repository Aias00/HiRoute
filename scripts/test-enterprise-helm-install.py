#!/usr/bin/env python3
"""Exercise staged installation and recovery without accessing a cluster."""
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
        self.upgrade_inputs = []
        self.phase = "management"
        self.version = install.version()
        self.name = "hiroute"
        self.namespace = "site"
        self.revision = 4
        self.traffic = None
        self.gateway_template = None
        self.gateway_ready = True
        self.ready_endpoints = 2
        self.paused = False
        self.bootstrap = False
        self.jobs = []
        self.failed = None
        self.fail_after_upgrade = False
        self.fail_gateway_rollout_after_upgrade = False
        self.status = "deployed"
        self.unexpected_endpoint = False
        self.selector_extra = {}
        self.service_owner = "hiroute"
        self.release_changed_during_rollout = False
        self.args = ["--context", "kind-fixture", "-n", "site"]

    def set_phase(self, phase):
        self.phase = phase
        self.traffic = {"gateway": "closed", "serving": "accepted"}.get(phase)
        self.gateway_template = self.traffic

    def metadata(self, name, owner="hiroute"):
        return {"name": name, "namespace": "site", "labels": {"app.kubernetes.io/managed-by": "Helm"},
                "annotations": {"meta.helm.sh/release-name": owner,
                                "meta.helm.sh/release-namespace": "site"}}

    def saved_values(self):
        return {"phase": self.phase, "workspace": "retained/recovery",
                "management": {"paused": self.paused, "image": "example.invalid/management:fixture"},
                "gateway": {"replicas": 2, "image": "example.invalid/gateway:fixture"},
                "bootstrap": {"enabled": self.bootstrap}}

    def run_command(self, args, **kwargs):
        self.calls.append(args)
        self.assertIn("kind-fixture", args)
        self.assertIn("site", args)
        if self.failed and self.failed in args:
            raise subprocess.CalledProcessError(1, args)
        data = {}
        if "list" in args:
            self.assertEqual(args[args.index("--filter") + 1], "^hiroute$")
            self.assertIn("--all", args)
            data = [{"name": self.name, "namespace": self.namespace, "revision": str(self.revision),
                     "chart": "hiroute-" + self.version, "status": self.status}]
        elif "get" in args and "values" in args:
            self.assertEqual(args[args.index("values") + 1], "hiroute")
            self.assertEqual(args[args.index("--revision") + 1], str(self.revision))
            self.assertIn("--all", args)
            data = self.saved_values()
        elif "rollout" in args:
            if self.release_changed_during_rollout:
                self.revision += 1
            if "deployment/hiroute-gateway" in args and not self.gateway_ready:
                raise subprocess.CalledProcessError(1, args)
        elif "service" in args:
            self.assertIn("hiroute-gateway", args)
            if self.traffic is None:
                if "--ignore-not-found" in args:
                    return subprocess.CompletedProcess(args, 0, "")
                raise subprocess.CalledProcessError(1, args)
            data = {"metadata": self.metadata("hiroute-gateway", self.service_owner),
                    "spec": {"selector": {"app.kubernetes.io/name": "hiroute-gateway",
                                          "hiroute.io/traffic": self.traffic, **self.selector_extra}}}
        elif "endpointslices" in args:
            self.assertIn("kubernetes.io/service-name=hiroute-gateway", args)
            count = self.ready_endpoints if self.traffic == "accepted" or self.unexpected_endpoint else 0
            endpoints = [{"conditions": {"ready": True},
                          "targetRef": {"kind": "Pod", "uid": f"pod-{number}"}} for number in range(count)]
            data = {"items": [{"endpoints": endpoints}, {"endpoints": endpoints}]}
        elif "jobs" in args:
            data = {"items": self.jobs}
        elif "deployment" in args:
            name = args[args.index("deployment") + 1]
            component = name.removeprefix("hiroute-")
            if component == "gateway" and self.gateway_template is None:
                if "--ignore-not-found" in args:
                    return subprocess.CompletedProcess(args, 0, "")
                raise subprocess.CalledProcessError(1, args)
            labels = {"hiroute.io/traffic": "accepted"} if (
                component == "gateway" and self.gateway_template == "accepted") else {}
            data = {"metadata": self.metadata(name),
                    "spec": {"replicas": 1 if component == "management" else 2,
                             "template": {"metadata": {"labels": labels},
                                          "spec": {"containers": [
                                              {"name": component, "image": self.saved_values()[component]["image"]}
                                          ]}}}}
        elif "upgrade" in args:
            self.upgrade_inputs.append(kwargs.get("input"))
            phase = next(arg.split("=")[1] for arg in args if arg.startswith("phase="))
            self.set_phase(phase)
            self.revision += 1
            self.status = "failed" if self.fail_after_upgrade else "deployed"
            if self.fail_after_upgrade:
                self.gateway_ready = False
                raise subprocess.CalledProcessError(1, args)
            if self.fail_gateway_rollout_after_upgrade:
                self.gateway_ready = False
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
        self.set_phase("gateway")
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
        self.set_phase("serving")
        with self.assertRaises(SystemExit):
            self.invoke("gateway")
        self.assertFalse(self.writes())

    def test_serve_checks_release_and_readiness_before_opening(self):
        self.set_phase("gateway")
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
            self.set_phase(phase)
            self.version, self.traffic = version, traffic
            with self.assertRaises(SystemExit):
                self.invoke("serve", "--accepted")
            self.assertFalse(self.writes())

    def test_rollout_failure_prevents_opening(self):
        self.set_phase("gateway")
        self.failed = "deployment/hiroute-gateway"
        with self.assertRaises(subprocess.CalledProcessError):
            self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())

    def test_repeat_deployed_target_only_rechecks_after_post_upgrade_rollout_failure(self):
        for source, target, command, traffic in [
            ("management", "gateway", ["gateway"], "closed"),
            ("gateway", "serving", ["serve", "--accepted"], "accepted"),
        ]:
            with self.subTest(target=target):
                self.set_phase(source)
                self.gateway_ready = True
                self.fail_gateway_rollout_after_upgrade = True
                self.calls.clear()
                with self.assertRaises(subprocess.CalledProcessError):
                    self.invoke(*command)
                self.assertEqual((self.phase, self.traffic, self.status), (target, traffic, "deployed"))
                self.assertEqual(len(self.writes()), 1)
                self.calls.clear()
                with self.assertRaises(subprocess.CalledProcessError):
                    self.invoke(*command)
                self.assertFalse(self.writes())
                self.gateway_ready = True
                self.invoke(*command)
                self.assertFalse(self.writes())
                self.assertIn("endpointslices", self.calls[-1])

    def test_failed_target_recovery_reapplies_its_values_with_partial_rollout(self):
        for source, target, command, traffic in [
            ("management", "gateway", ["gateway"], "closed"),
            ("gateway", "serving", ["serve", "--accepted"], "accepted"),
        ]:
            with self.subTest(target=target):
                self.set_phase(source)
                self.gateway_ready = True
                self.ready_endpoints = 1
                self.fail_after_upgrade = True
                self.calls.clear()
                with self.assertRaises(subprocess.CalledProcessError):
                    self.invoke(*command)
                self.assertEqual((self.phase, self.traffic, self.status, self.gateway_ready),
                                 (target, traffic, "failed", False))
                self.calls.clear()
                with self.assertRaisesRegex(SystemExit, "--recover"):
                    self.invoke(*command)
                self.assertFalse(self.writes())

                failed_values = self.saved_values()
                def finish_rollout(args, **kwargs):
                    result = self.run_command(args, **kwargs)
                    if "upgrade" in args:
                        self.gateway_ready = True
                        self.ready_endpoints = 2
                    return result

                self.calls.clear()
                self.fail_after_upgrade = False
                with patch.object(subprocess, "run", side_effect=finish_rollout):
                    install.main(self.args + command + ["--recover"])
                write, = self.writes()
                self.assertIn("phase=" + target, write)
                self.assertIn("bootstrap.enabled=false", write)
                self.assertIn("--reset-values", write)
                self.assertEqual(write[write.index("-f") + 1], "-")
                self.assertFalse(set(write) & {"--reuse-values", "--atomic", "--rollback-on-failure",
                                               "--cleanup-on-fail", "--force", "--install"})
                self.assertFalse(any("deployment/hiroute-gateway" in call
                                     for call in self.calls[:self.calls.index(write)]))
                self.assertEqual(json.loads(self.upgrade_inputs[-1]), failed_values)
                self.assertEqual((self.phase, self.traffic, self.status), (target, traffic, "deployed"))
                self.assertIn("endpointslices", self.calls[-1])
                self.calls.clear()
                self.invoke(*command, "--recover")
                self.assertFalse(self.writes())

    def test_failed_serving_with_closed_service_still_requires_healthy_closed_gate(self):
        self.set_phase("serving")
        self.status = "failed"
        self.traffic = self.gateway_template = "closed"
        self.gateway_ready = False
        with self.assertRaises(subprocess.CalledProcessError):
            self.invoke("serve", "--accepted", "--recover")
        self.assertFalse(self.writes())
        self.gateway_ready = True
        self.invoke("serve", "--accepted", "--recover")
        self.assertEqual(self.traffic, "accepted")
        self.assertEqual(len(self.writes()), 1)

    def test_failed_closed_gateway_can_recreate_resources_with_no_endpoints(self):
        self.set_phase("gateway")
        self.traffic = self.gateway_template = None
        self.status = "failed"
        self.invoke("gateway", "--recover")
        self.assertEqual((self.phase, self.traffic, self.status), ("gateway", "closed", "deployed"))
        self.assertEqual(len(self.writes()), 1)

    def test_failed_gateway_with_open_service_cannot_be_implicitly_closed(self):
        self.set_phase("gateway")
        self.status = "failed"
        self.traffic = "accepted"
        with self.assertRaises(SystemExit):
            self.invoke("gateway", "--recover")
        self.assertFalse(self.writes())

    def test_recovery_never_advances_from_previous_phase_or_bypasses_acceptance(self):
        self.set_phase("serving")
        for status in ("deployed", "failed"):
            self.status = status
            with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
                self.invoke("serve", "--recover")
        self.assertFalse(self.calls)
        self.set_phase("gateway")
        for status in ("deployed", "failed"):
            self.status = status
            with self.assertRaises(SystemExit):
                self.invoke("serve", "--accepted", "--recover")
        self.assertFalse(self.writes())

    def test_recovery_needs_exact_release_chart_closed_bootstrap_and_owned_service(self):
        self.set_phase("serving")
        self.status = "failed"
        for attr, value in [
            ("name", "hiroute-neighbor"), ("namespace", "neighbor"), ("revision", 0),
            ("version", "0.1.0"), ("status", "pending-upgrade"), ("bootstrap", True),
            ("paused", True), ("service_owner", "neighbor"), ("selector_extra", {"other": "value"}),
            ("jobs", [{"metadata": {"name": "hiroute-bootstrap-r3"}, "status": {"active": 1}}]),
        ]:
            with self.subTest(attr=attr), patch.object(self, attr, value):
                with self.assertRaises(SystemExit):
                    self.invoke("serve", "--accepted", "--recover")
                self.assertFalse(self.writes())

    def test_open_service_recheck_requires_all_distinct_ready_replicas(self):
        self.set_phase("serving")
        self.ready_endpoints = 1
        with patch.object(install.time, "monotonic", side_effect=[0, 31]):
            with self.assertRaisesRegex(SystemExit, "Ready endpoints"):
                self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())
        self.ready_endpoints = 2
        self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())

    def test_release_change_during_readiness_checks_blocks_write(self):
        self.set_phase("gateway")
        self.release_changed_during_rollout = True
        with self.assertRaisesRegex(SystemExit, "revision changed"):
            self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())


if __name__ == "__main__":
    unittest.main()
