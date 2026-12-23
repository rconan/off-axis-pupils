"""Offline tests of the API handler with in-memory S3 and Batch stubs: python3 -m pytest lambda/tests"""

import io
import json
import os
import sys

import pytest
from botocore.exceptions import ClientError

os.environ.update(BUCKET="b", JOB_QUEUE="q", JOB_DEFINITION="d", AWS_DEFAULT_REGION="us-west-2")
sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import handler  # noqa: E402


class S3:
    def __init__(self):
        self.objects = {}

    def get_object(self, Bucket, Key):
        if Key not in self.objects:
            raise ClientError({"Error": {"Code": "NoSuchKey"}}, "GetObject")
        return {"Body": io.BytesIO(self.objects[Key])}

    def put_object(self, Bucket, Key, Body, ContentType=None):
        self.objects[Key] = Body

    def get_paginator(self, name):
        s3 = self

        class P:
            def paginate(self, Bucket, Prefix):
                yield {"Contents": [{"Key": k, "Size": len(v)} for k, v in s3.objects.items() if k.startswith(Prefix)]}

        return P()

    def generate_presigned_url(self, op, Params, ExpiresIn):
        return f"https://signed/{Params['Key']}"


class Batch:
    def __init__(self):
        self.jobs = {}

    def submit_job(self, **kw):
        jid = f"job{len(self.jobs)}"
        self.jobs[jid] = {"jobId": jid, "status": "SUBMITTED", **kw}
        return {"jobId": jid}

    def describe_jobs(self, jobs):
        return {"jobs": [self.jobs[j] for j in jobs if j in self.jobs]}


@pytest.fixture
def aws(monkeypatch):
    s3, batch = S3(), Batch()
    monkeypatch.setattr(handler, "s3", s3)
    monkeypatch.setattr(handler, "batch", batch)
    return s3, batch


def call(route, body=None, rid=None):
    event = {
        "routeKey": route,
        "requestContext": {"authorizer": {"jwt": {"claims": {"email": "a@b.c"}}}},
        "body": json.dumps(body) if body is not None else None,
        "pathParameters": {"id": rid} if rid else {},
    }
    r = handler.handler(event, None)
    return r["statusCode"], json.loads(r["body"])


@pytest.mark.parametrize(
    "body",
    [{"fields": [20]}, {"fields": []}, {"fields": ["6"]}, {"fields": [True]}, {"axes": ["z"]},
     {"n_px": 10}, {"n_px": 1001.5}, {"n_px": 99999}, {"foo": 1}, [1, 2]],
)
def test_rejects(aws, body):
    code, out = call("POST /jobs", body)
    assert code == 400, out
    assert not aws[1].jobs


def test_submit_dedup_and_results(aws):
    s3, batch = aws
    code, out = call("POST /jobs", {"fields": [10, 6, 8, 0, 6.0], "axes": ["y", "x"]})
    assert code == 202
    rid = out["id"]
    job = batch.jobs["job0"]
    assert job["parameters"] == {"fields": "0,6,8,10", "axes": "x,y", "n_px": "1001",
                                 "output": f"s3://b/off-axis-pupils/{rid}"}
    # the same request in another order does not resubmit
    code, out = call("POST /jobs", {"fields": [0, 6, 8, 10]})
    assert (code, out["id"], len(batch.jobs)) == (200, rid, 1)
    job["status"] = "RUNNING"
    code, out = call("GET /jobs/{id}", rid=rid)
    assert (code, out["status"]) == (200, "RUNNING") and "files" not in out
    # the job writes its results, the manifest last
    s3.objects[f"off-axis-pupils/{rid}/montage.png"] = b"png"
    s3.objects[f"off-axis-pupils/{rid}/manifest.json"] = json.dumps({"n_px": 1001}).encode()
    code, out = call("GET /jobs/{id}", rid=rid)
    assert out["status"] == "SUCCEEDED" and out["manifest"] == {"n_px": 1001}
    assert sorted(f["name"] for f in out["files"]) == ["manifest.json", "montage.png"]


def test_failed_job_is_resubmitted(aws):
    _, batch = aws
    _, out = call("POST /jobs", {})
    batch.jobs["job0"]["status"] = "FAILED"
    batch.jobs["job0"]["statusReason"] = "boom"
    code, st = call("GET /jobs/{id}", rid=out["id"])
    assert (st["status"], st["reason"]) == ("FAILED", "boom")
    code, again = call("POST /jobs", {})
    assert (code, again["id"], len(batch.jobs)) == (202, out["id"], 2)


def test_status_errors(aws):
    assert call("GET /jobs/{id}", rid="../etc")[0] == 400
    assert call("GET /jobs/{id}", rid="0123456789abcdef")[0] == 404
