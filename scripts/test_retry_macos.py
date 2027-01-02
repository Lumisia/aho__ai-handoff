"""Exercise the hosted-runner retry policy without touching GitHub."""

import unittest
from unittest.mock import Mock

from retry_macos import retry


class RetryTests(unittest.TestCase):
    def setUp(self):
        self.run = dict(
            id=123, run_attempt=1, status="completed", conclusion="failure",
            path=".github/workflows/ci-macos.yml", event="push", head_branch="master",
            head_repository={"full_name": "owner/repo"},
        )
        self.job = dict(
            id=42, status="completed", conclusion="cancelled", runner_id=0,
            runner_name="", steps=[], labels=["macos-latest"],
        )
        self.jobs = [self.job]
        self.annotations = [
            dict(annotation_level="failure",
                 message="The job was not acquired by Runner of type hosted even after multiple attempts"),
            dict(annotation_level="notice",
                 message="Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times."),
        ]
        self.live = self.run.copy()
        self.post = Mock()

    def api(self, endpoint, method="GET"):
        if method == "POST":
            self.post(endpoint)
        elif endpoint == "actions/runs/123":
            return self.live
        elif endpoint == f"actions/runs/123/attempts/{self.run['run_attempt']}/jobs?per_page=100":
            return {"jobs": self.jobs, "total_count": len(self.jobs)}
        elif endpoint in ("check-runs/42/annotations?per_page=100",
                          "check-runs/43/annotations?per_page=100"):
            return self.annotations
        else:
            self.fail(endpoint)

    def check(self):
        retry(self.run, "owner/repo", self.api)

    def test_retry_only_the_unassigned_job(self):
        self.check()
        self.post.assert_called_once_with("actions/jobs/42/rerun")

    def test_release_retains_successful_builds_and_dependent_publish(self):
        self.run.update(path=".github/workflows/release.yml", head_branch="v2.3.2")
        self.job.update(labels=["macos-15"])
        self.jobs += [dict(conclusion="success"), dict(conclusion="skipped")]
        self.check()
        self.post.assert_called_once_with("actions/jobs/42/rerun")

    def test_multiple_confirmed_misses_submit_one_request(self):
        self.run.update(path=".github/workflows/release.yml", head_branch="v2.3.2")
        self.jobs.append(dict(self.job, id=43, labels=["macos-15-intel"]))
        self.check()
        self.post.assert_called_once_with("actions/runs/123/rerun-failed-jobs")

    def test_capacity_notice_alone_is_not_an_acquisition_failure(self):
        self.annotations.pop(0)
        self.check()
        self.post.assert_not_called()

    def test_never_retry_real_errors_or_manual_cancellations(self):
        for change in [dict(runner_id=987), dict(runner_name="assigned"),
                       dict(steps=[{"name": "Set up job"}]), dict(labels=["ubuntu-latest"]),
                       dict(conclusion="timed_out"), dict(status="queued")]:
            with self.subTest(change=change):
                self.jobs = [dict(self.job, **change)]
                self.check()
                self.post.assert_not_called()
        self.jobs = [self.job, dict(self.job, id=43, runner_id=765, conclusion="failure")]
        self.check()
        self.post.assert_not_called()

    def test_ignore_untrusted_or_stale_runs_and_limit_attempts(self):
        for change in [dict(event="pull_request"), dict(head_branch="dev"),
                       dict(path=".github/workflows/other.yml"),
                       dict(head_repository={"full_name": "fork/repo"}),
                       dict(conclusion="cancelled"), dict(conclusion="success"),
                       dict(run_attempt=3)]:
            with self.subTest(change=change):
                retry(dict(self.run, **change), "owner/repo", self.api)
                self.post.assert_not_called()
        self.live.update(run_attempt=2)
        self.check()
        self.post.assert_not_called()


if __name__ == "__main__":
    unittest.main()
