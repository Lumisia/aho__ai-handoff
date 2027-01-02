"""Requeue confirmed macOS runner acquisition failures, never build failures."""

import json
import os
from pathlib import Path
import subprocess


MAX_ATTEMPTS = 3  # initial run plus at most two retries
ACQUISITION_ERROR = "The job was not acquired by Runner of type hosted even after multiple attempts"


def eligible_run(run, repo):
    if (run["status"] != "completed" or run["conclusion"] != "failure"
            or not 1 <= run["run_attempt"] < MAX_ATTEMPTS
            or (run.get("head_repository") or {}).get("full_name") != repo):
        return False
    if run["path"] == ".github/workflows/ci-macos.yml":
        return run["event"] == "push" and run["head_branch"] == "master"
    if run["path"] == ".github/workflows/release.yml":
        return run["event"] == "workflow_dispatch" or (
            run["event"] == "push" and run["head_branch"].startswith("v")
        )
    return False


def unassigned(job, api):
    # A capacity notice can also appear on successful jobs. Require the
    # explicit acquisition error, no assigned runner and no executed steps.
    if (job["status"] != "completed" or job["conclusion"] not in ("cancelled", "failure")
            or job["runner_id"] or job["runner_name"] or job["steps"] != []
            or not any(label.startswith("macos-") for label in job["labels"])):
        return False
    annotations = api(f"check-runs/{job['id']}/annotations?per_page=100")
    return any(
        note["annotation_level"] == "failure"
        and note["message"].rstrip(".") == ACQUISITION_ERROR
        for note in annotations
    )


def retry(run, repo, api):
    if not eligible_run(run, repo):
        return
    endpoint = f"actions/runs/{run['id']}"
    attempt = run["run_attempt"]
    page = api(f"{endpoint}/attempts/{attempt}/jobs?per_page=100")
    # Never retry a mixed failure or a partial view of a run. On release,
    # publish is skipped until every required build has succeeded.
    if page["total_count"] != len(page["jobs"]):
        return
    failed = [job for job in page["jobs"] if job["conclusion"] not in ("success", "skipped")]
    if not failed or not all(unassigned(job, api) for job in failed):
        print("No isolated macOS runner acquisition failure.")
        return

    # A maintainer may already have retried the run while this job queued.
    current = api(endpoint)
    if current["run_attempt"] != attempt or not eligible_run(current, repo):
        print("Run changed; leaving it alone.")
        return
    # Use one request to avoid racing GitHub's per-run rerun lock.
    target = (f"actions/jobs/{failed[0]['id']}/rerun" if len(failed) == 1
              else f"{endpoint}/rerun-failed-jobs")
    print(f"Retrying {len(failed)} unassigned macOS job(s), attempt {attempt+1}/{MAX_ATTEMPTS}.")
    api(target, method="POST")


def main():
    repo = os.environ["GITHUB_REPOSITORY"]
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))

    def api(endpoint, method="GET"):
        # Only use this repository's API, never URLs from the triggering run.
        result = subprocess.check_output(
            ["gh", "api", "--method", method, f"repos/{repo}/{endpoint}"], timeout=30,
        )
        if method == "GET":
            return json.loads(result)

    retry(event["workflow_run"], repo, api)


if __name__ == "__main__":
    main()
