#!/usr/bin/env python3
"""One bounded same-source retry for a failed Core CPU matrix.

The in-run Recovery job requests a terminal helper; the helper checks the
original run again before using GitHub's native rerun-failed-jobs endpoint.
No compiler, artifact, ABI, manifest, signing or publication gate is waived.
"""
from __future__ import annotations
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import time

REPO="rustwrt/sponsorblocktv-core"
WORKFLOW=".github/workflows/core.yml"
SHA=re.compile(r"[0-9a-f]{40}")
FAILED={"failure","timed_out"}
ACTIVE={"queued","in_progress","requested","waiting","pending"}


def planned_names(root):
    targets=json.loads((root/"ci/matrix.json").read_text())["targets"]
    names=["Build "+target["arch"] for target in targets
           if target["status"]=="active" and target["builder"]=="static"]
    if len(targets)!=35 or len(names)!=35 or len(set(names))!=35:
        raise ValueError("recovery requires exact full matrix")
    return set(names)


class Github:
    def __init__(self,repo):
        if repo!=REPO: raise ValueError("unexpected repository")
        self.repo=repo
    def api(self,path):
        result=subprocess.run(["gh","api",f"repos/{self.repo}/{path}"],capture_output=True,timeout=20,check=True)
        if len(result.stdout)>2*1024*1024: raise ValueError("API response exceeded bound")
        return json.loads(result.stdout)
    def run(self,rid):
        return self.api(f"actions/runs/{rid}")
    def head(self):
        return self.api("git/ref/heads/main")["object"]["sha"]
    def jobs(self,rid):
        # This workflow has 39 jobs; reject incomplete or extra inventory.
        data=self.api(f"actions/runs/{rid}/attempts/1/jobs?per_page=100&page=1")
        rows=data["jobs"]
        if not isinstance(rows,list) or len(rows)>100 or data["total_count"]!=len(rows):
            raise ValueError("incomplete attempt job inventory")
        return rows
    def artifacts(self,rid):
        data=self.api(f"actions/runs/{rid}/artifacts?per_page=100&page=1")
        rows=data["artifacts"]
        if not isinstance(rows,list) or len(rows)>100 or data["total_count"]!=len(rows):
            raise ValueError("incomplete artifact inventory")
        return rows
    def dispatch(self,rid,sha):
        # No automatic write retry after an uncertain response.
        subprocess.run(["gh","workflow","run","core-recovery.yml","--repo",self.repo,
                        "--ref","main","-f",f"source_run={rid}","-f",f"source_sha={sha}"],timeout=30,check=True)
    def rerun_failed(self,rid):
        subprocess.run(["gh","api","--method","POST",f"repos/{self.repo}/actions/runs/{rid}/rerun-failed-jobs"],timeout=30,check=True)


def source(github,rid,sha,root):
    if type(rid) is not int or rid<=0 or not SHA.fullmatch(sha): raise ValueError("invalid source identity")
    run=github.run(rid)
    if (run.get("id")!=rid or run.get("path")!=WORKFLOW or run.get("event")!="push"
            or run.get("head_branch")!="main" or run.get("head_sha")!=sha
            or (run.get("head_repository") or {}).get("full_name")!=REPO
            or (run.get("repository") or {}).get("full_name")!=REPO):
        raise ValueError("untrusted source workflow")
    if github.head()!=sha or subprocess.check_output(["git","rev-parse","HEAD"],cwd=root,text=True).strip()!=sha:
        raise ValueError("source/main changed; do not retry obsolete Core")
    return run


def failed_matrix(github,rid,sha,root,terminal):
    expected=planned_names(root)
    rows=github.jobs(rid)
    jobs={}
    ids=set()
    for row in rows:
        name=row.get("name");jid=row.get("id")
        if (name not in expected|{"plan","Recovery","aggregate","release"} or name in jobs
                or type(jid) is not int or jid<=0 or jid in ids or row.get("run_id")!=rid
                or row.get("run_attempt")!=1 or row.get("head_sha")!=sha):
            raise ValueError("job identity or attempt mismatch")
        jobs[name]=row;ids.add(jid)
    if not expected|{"plan","Recovery"} <= set(jobs):
        raise ValueError("missing full planned matrix or Recovery job")
    if jobs["plan"]["status"]!="completed" or jobs["plan"]["conclusion"]!="success":
        raise ValueError("plan/policy gate failed; exact manual review required")
    failed=set()
    for name in expected:
        row=jobs[name]
        if row.get("status")!="completed" or row.get("conclusion") not in FAILED|{"success"}:
            raise ValueError("unconfirmed/cancelled matrix; exact manual review required")
        if row["conclusion"] in FAILED:
            # Explicit toolchain trust failure needs review, not a retry loop.
            # A native build retry re-runs every ABI/smoke gate from scratch.
            if any(step.get("name")=="Verify restored toolchain before native build"
                   and step.get("conclusion") in FAILED for step in row.get("steps",[])):
                raise ValueError("toolchain verification failed; manual review required")
            failed.add(name)
    if not failed:raise ValueError("there are no failed CPUs to retry")
    if terminal:
        if jobs["Recovery"]["status"]!="completed" or jobs["Recovery"]["conclusion"]!="success":
            raise ValueError("source Recovery did not successfully request retry")
        if not {"aggregate","release"}<=set(jobs): raise ValueError("missing downstream gate jobs")
        for name in ("aggregate","release"):
            if jobs[name]["status"]!="completed" or jobs[name]["conclusion"]!="skipped":
                raise ValueError("unexpected aggregate/release result; manual review required")
    else:
        if jobs["Recovery"]["status"]!="in_progress": raise ValueError("Recovery is not running")
        for name in ("aggregate","release"):
            row=jobs.get(name)
            if row and row.get("status") not in {"queued","waiting","pending","completed"}:
                raise ValueError("unexpected active publication")
            if row and row.get("status")=="completed" and row.get("conclusion")!="skipped":
                raise ValueError("unexpected downstream result")
    # Successful CPU artifacts must remain available under the same run/source.
    # Failed CPU uploads (e.g. failed cache save afterwards) may exist and
    # will be replaced by just that CPU on the native rerun.
    names=set();artifact_ids=set()
    allowed={"sponsorblocktv-core-"+name[6:]+"-"+sha for name in expected}
    success={"sponsorblocktv-core-"+name[6:]+"-"+sha for name in expected-failed}
    for row in github.artifacts(rid):
        name=row.get("name");aid=row.get("id");origin=row.get("workflow_run") or {}
        if (origin.get("id")!=rid or origin.get("head_sha")!=sha or name not in allowed or name in names or type(aid) is not int or aid<=0 or aid in artifact_ids
                or row.get("expired") is not False or not re.fullmatch(r"sha256:[0-9a-f]{64}",row.get("digest") or "")
                or type(row.get("size_in_bytes")) is not int or not 0<row["size_in_bytes"]<=256*1024*1024):
            raise ValueError("invalid/duplicate/expired source artifact")
        names.add(name);artifact_ids.add(aid)
    if not success<=names:raise ValueError("successful CPU artifacts missing; native partial rerun unsafe")
    return sorted(failed)


def request(github,rid,sha,root,env):
    if (env.get("GITHUB_REPOSITORY")!=REPO or env.get("GITHUB_EVENT_NAME")!="push"
            or env.get("GITHUB_REF")!="refs/heads/main" or env.get("GITHUB_JOB")!="recovery"
            or env.get("GITHUB_RUN_ATTEMPT")!="1" or env.get("GITHUB_RUN_ID")!=str(rid)
            or env.get("GITHUB_SHA")!=sha):raise ValueError("only original main Recovery job can request")
    run=source(github,rid,sha,root)
    if run.get("run_attempt")!=1 or run.get("status")!="in_progress":raise ValueError("not original active attempt")
    failed=failed_matrix(github,rid,sha,root,False)
    # Recheck source immediately before the single dispatch.
    run=source(github,rid,sha,root)
    if run.get("run_attempt")!=1 or run.get("status")!="in_progress":raise ValueError("source changed before dispatch")
    github.dispatch(rid,sha)
    print("Requested one native CPU recovery after terminal origin:",", ".join(failed))


def terminal_retry(github,rid,sha,root,wait_seconds=600,clock=time.monotonic,pause=time.sleep):
    if not 1<=wait_seconds<=600:raise ValueError("invalid terminal wait")
    deadline=clock()+wait_seconds
    while clock()<deadline:
        run=source(github,rid,sha,root)
        attempt=run.get("run_attempt")
        if type(attempt) is int and attempt>=2:
            print("Original run already rerun; do not dispatch another attempt")
            return False
        if attempt!=1:raise ValueError("invalid run attempt")
        if run.get("status")=="completed":break
        if run.get("status") not in ACTIVE:raise ValueError("unexpected run status")
        pause(min(10,max(0,deadline-clock())))
    else:raise ValueError("source has not become terminal; manual review required")
    if run.get("conclusion") not in FAILED:raise ValueError("source did not fail eligible CPU work")
    failed=failed_matrix(github,rid,sha,root,True)
    run=source(github,rid,sha,root)
    if run.get("run_attempt")!=1 or run.get("status")!="completed" or run.get("conclusion") not in FAILED:
        raise ValueError("source state changed before retry")
    github.rerun_failed(rid)
    print("Requested native retry of failed CPUs only:",", ".join(failed))
    # Keep the helper's concurrency group until the rerun is visible. Never
    # repeat POST even if acknowledgement/status lookup fails.
    confirm=clock()+60
    while clock()<confirm:
        current=github.run(rid)
        if current.get("run_attempt")==2 or current.get("status") in ACTIVE:
            return True
        pause(min(5,max(0,confirm-clock())))
    raise ValueError("native retry acknowledgement not visible; manual review required, never replay POST")


def aggregate_ids(github,rid,sha,root):
    """Exact immutable artifact IDs, not a directory-merging name glob.

    For main push aggregates, successful CPU artifacts span the native run's
    attempts. The original 35 binaries groups must each have one unique ID.
    Prior aggregate output from an explicit manual rerun is never consumed.
    """
    if type(rid) is not int or rid<=0 or not SHA.fullmatch(sha):raise ValueError("invalid aggregate source")
    expected={"sponsorblocktv-core-"+name[6:]+"-"+sha for name in planned_names(root)}
    found={};ids=set()
    for row in github.artifacts(rid):
        n=row.get("name");aid=row.get("id");origin=row.get("workflow_run") or {}
        if (origin.get("id")!=rid or origin.get("head_sha")!=sha or type(aid) is not int or aid<=0
                or aid in ids or row.get("expired") is not False
                or not re.fullmatch(r"sha256:[0-9a-f]{64}",row.get("digest") or "")
                or type(row.get("size_in_bytes")) is not int or row["size_in_bytes"]<=0):
            raise ValueError("invalid aggregate artifact identity")
        ids.add(aid)
        if n=="sponsorblocktv-core-105-"+sha:continue
        if n not in expected or n in found:raise ValueError("duplicate/unexpected CPU artifact")
        found[n]=aid
    if set(found)!=expected:raise ValueError("aggregate requires exactly 35 CPU artifacts")
    return ",".join(str(found[name]) for name in sorted(found))


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action",choices=("request","terminal-retry","aggregate-ids"))
    parser.add_argument("--repo",required=True)
    parser.add_argument("--run",type=int,required=True)
    parser.add_argument("--source",required=True)
    args=parser.parse_args();github=Github(args.repo);root=Path.cwd()
    if args.action=="request":request(github,args.run,args.source,root,os.environ)
    elif args.action=="terminal-retry":terminal_retry(github,args.run,args.source,root)
    else:print(aggregate_ids(github,args.run,args.source,root))

if __name__=="__main__":main()
