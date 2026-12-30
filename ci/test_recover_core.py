#!/usr/bin/env python3
"""Test only mocked Actions state. No API writes or actual builds."""
import copy
from pathlib import Path
import unittest
from unittest.mock import patch
import recover_core as recovery

ROOT=Path(__file__).resolve().parent.parent
SRC="a"*40
RID=123
NAMES=recovery.planned_names(ROOT)
FAILED={"Build arm_fa526","Build armeb_xscale"}
ENV={"GITHUB_REPOSITORY":recovery.REPO,"GITHUB_EVENT_NAME":"push","GITHUB_REF":"refs/heads/main",
     "GITHUB_JOB":"recovery","GITHUB_RUN_ATTEMPT":"1","GITHUB_RUN_ID":str(RID),"GITHUB_SHA":SRC}

class Fake:
    def __init__(self,terminal=False):
        self.value={"id":RID,"path":recovery.WORKFLOW,"event":"push","head_branch":"main","head_sha":SRC,
                    "repository":{"full_name":recovery.REPO},"head_repository":{"full_name":recovery.REPO},
                    "run_attempt":1,"status":"completed" if terminal else "in_progress",
                    "conclusion":"failure" if terminal else None}
        self.job_rows=[];self.artifact_rows=[];self.dispatched=[];self.retried=[];self.main=SRC;self.t=0
        for i,name in enumerate(sorted(NAMES|{"plan","Recovery","aggregate","release"}),1):
            state="failure" if name in FAILED else "success"
            status="completed"
            if name in {"aggregate","release"}:state="skipped";status="completed" if terminal else "queued"
            if name=="Recovery" and not terminal:status="in_progress";state=None
            self.job_rows.append({"id":i,"run_id":RID,"run_attempt":1,"head_sha":SRC,"name":name,
                                  "status":status,"conclusion":state})
            if name in NAMES-FAILED:
                self.artifact_rows.append({"id":i,"name":"sponsorblocktv-core-"+name[6:]+"-"+SRC,
                                           "expired":False,"digest":"sha256:"+"0"*64,"size_in_bytes":100,
                                           "workflow_run":{"id":RID,"head_sha":SRC}})
    def run(self,rid):self.verify_id(rid);return copy.deepcopy(self.value)
    def head(self):return self.main
    def jobs(self,rid):self.verify_id(rid);return copy.deepcopy(self.job_rows)
    def artifacts(self,rid):self.verify_id(rid);return copy.deepcopy(self.artifact_rows)
    def dispatch(self,rid,sha):self.verify_id(rid);self.dispatched.append((rid,sha))
    def rerun_failed(self,rid):self.verify_id(rid);self.retried.append(rid);self.value.update(run_attempt=2,status="queued")
    def verify_id(self,rid):assert rid==RID
    def pause(self,n):self.t+=n
    def job(self,name):return next(j for j in self.job_rows if j["name"]==name)

class RecoveryTests(unittest.TestCase):
    def setUp(self):
        patcher=patch.object(recovery.subprocess,"check_output",return_value=SRC+"\n");patcher.start();self.addCleanup(patcher.stop)
    def request(self,g,env=ENV):recovery.request(g,RID,SRC,ROOT,env)
    def retry(self,g,wait=60):return recovery.terminal_retry(g,RID,SRC,ROOT,wait,lambda:g.t,g.pause)
    def test_only_failed_original_main_push_dispatches(self):
        g=Fake();self.request(g);self.assertEqual(g.dispatched,[(RID,SRC)]);self.assertEqual(g.retried,[])
        for field,value in [("GITHUB_EVENT_NAME","workflow_dispatch"),("GITHUB_EVENT_NAME","pull_request"),
                            ("GITHUB_JOB","build"),("GITHUB_RUN_ATTEMPT","2"),("GITHUB_REF","refs/heads/trial")]:
            g=Fake()
            with self.assertRaises(ValueError):self.request(g,{**ENV,field:value})
            self.assertEqual(g.dispatched,[])
    def test_native_rerun_only_terminal_verified_once(self):
        g=Fake(True);self.assertTrue(self.retry(g));self.assertEqual(g.retried,[RID]);self.assertFalse(self.retry(g));self.assertEqual(g.retried,[RID])
        g=Fake();g.value.update(status="completed",conclusion="success")
        with self.assertRaises(ValueError):self.retry(g)
        self.assertEqual(g.retried,[])
    def test_waits_terminal_without_retrying_active_source(self):
        g=Fake();original=g.pause
        def finish(n):
            original(n)
            if g.t>=10:
                final=Fake(True);g.value=final.value;g.job_rows=final.job_rows
        g.pause=finish;self.assertTrue(self.retry(g));self.assertEqual(g.t,10);self.assertEqual(g.retried,[RID])
        g=Fake()
        with self.assertRaises(ValueError):self.retry(g,20)
        self.assertEqual(g.t,20);self.assertEqual(g.retried,[])
    def test_source_and_matrix_invalid_fail_closed(self):
        for bad in (
            lambda g:g.value.update(event="workflow_dispatch"),lambda g:g.value.update(head_branch="trial"),
            lambda g:g.value.update(path=".github/workflows/other.yml"),lambda g:g.value.update(head_sha="b"*40),
            lambda g:g.value.update(head_repository={"full_name":"fork/core"}),lambda g:setattr(g,"main","b"*40),
            lambda g:g.job("plan").update(conclusion="failure"),lambda g:g.job("Recovery").update(conclusion="failure"),
            lambda g:g.job("aggregate").update(conclusion="success"),lambda g:g.job("release").update(conclusion="failure"),
            lambda g:g.job("Build arm_fa526").update(conclusion="cancelled"),
            lambda g:g.job("Build arm_fa526").update(run_attempt=2),
            lambda g:g.job("Build arm_fa526").update(steps=[{"name":"Verify restored toolchain before native build","conclusion":"failure"}]),
            lambda g:g.job_rows.remove(g.job("Build arm_fa526")),lambda g:g.job_rows.append(copy.deepcopy(g.job("Build arm_fa526"))),
            lambda g:g.artifact_rows.pop(),lambda g:g.artifact_rows.append(copy.deepcopy(g.artifact_rows[0])),
            lambda g:g.artifact_rows[0].update(expired=True),lambda g:g.artifact_rows[0].update(digest="broken"),
            lambda g:g.artifact_rows[0].update(workflow_run={"id":999,"head_sha":SRC}),
            lambda g:g.job("Build arm_fa526").update(name="Build unknown"),
            lambda g:[g.job(name).update(conclusion="success") for name in FAILED],
        ):
            g=Fake(True);bad(g)
            with self.assertRaises(ValueError):self.retry(g)
            self.assertEqual(g.retried,[])
    def test_failed_cpu_artifact_from_late_cache_failure_allowed(self):
        g=Fake(True);g.artifact_rows.append({"id":999,"name":f"sponsorblocktv-core-arm_fa526-{SRC}","expired":False,
            "digest":"sha256:"+"0"*64,"size_in_bytes":100,"workflow_run":{"id":RID,"head_sha":SRC}})
        self.assertTrue(self.retry(g));self.assertEqual(g.retried,[RID])
    def test_unacknowledged_post_never_repeated(self):
        g=Fake(True);g.rerun_failed=lambda rid:g.retried.append(rid)
        with self.assertRaises(ValueError):self.retry(g)
        self.assertEqual(g.retried,[RID]);self.assertEqual(g.t,60)
    def test_aggregate_exact_immutable_ids_no_duplicate_merge(self):
        g=Fake(True)
        for i,name in enumerate(sorted(FAILED),1000):
            g.artifact_rows.append({"id":i,"name":"sponsorblocktv-core-"+name[6:]+"-"+SRC,
                                    "expired":False,"digest":"sha256:"+"0"*64,"size_in_bytes":100,
                                    "workflow_run":{"id":RID,"head_sha":SRC}})
        self.assertEqual(len(set(recovery.aggregate_ids(g,RID,SRC,ROOT).split(","))),35)
        # Duplicate names with different IDs cannot accidentally merge.
        g.artifact_rows.append({**g.artifact_rows[0],"id":2000})
        with self.assertRaises(ValueError):recovery.aggregate_ids(g,RID,SRC,ROOT)
        g.artifact_rows.pop();g.artifact_rows.pop()
        with self.assertRaises(ValueError):recovery.aggregate_ids(g,RID,SRC,ROOT)

    def test_workflows_keep_full_aggregate_release_gates(self):
        core=(ROOT/".github/workflows/core.yml").read_text();helper=(ROOT/".github/workflows/core-recovery.yml").read_text()
        self.assertNotIn("workflow_run:",helper)
        self.assertIn("workflow_dispatch:",helper);self.assertIn("github.run_attempt == 1",helper)
        block=core.split("\n  recovery:",1)[1].split("\n  aggregate:",1)[0]
        self.assertIn("github.event_name == 'push'",block);self.assertIn("github.run_attempt == 1",block)
        self.assertIn("needs.plan.outputs.publish == 'true'",block);self.assertIn("needs.build.result == 'failure'",block)
        self.assertIn("needs.plan.result == 'success'",block);self.assertIn("needs.plan.outputs.quick == 'false'",block)
        aggregate=core.split("\n  aggregate:",1)[1].split("\n  release:",1)[0]
        self.assertIn("needs: [plan, build, recovery]",aggregate)
        self.assertIn("if: always() && !cancelled() && needs.plan.result == 'success' && needs.build.result == 'success' && needs.plan.outputs.quick == 'false'",aggregate)
        self.assertIn("run-id: ${{ github.run_id }}",aggregate);self.assertIn("digest-mismatch: error",aggregate)
        self.assertIn("artifact-ids: ${{ steps.exact-artifacts.outputs.ids }}",aggregate)
        self.assertIn("overwrite: ${{ github.run_attempt > 1 }}",core)
        release=core.split("\n  release:",1)[1]
        self.assertIn("needs: [plan, aggregate]",release)
        self.assertIn("if: always() && !cancelled() && needs.plan.result == 'success' && needs.aggregate.result == 'success' && needs.plan.outputs.publish == 'true' && github.ref == 'refs/heads/main'",release)
        self.assertIn("--check-release",release)
        self.assertIn("Sign manifest.json",core);self.assertIn("Replace stable only after pending draft assets verify",core)

if __name__=="__main__":unittest.main()
