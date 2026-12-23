"""HTTP API for the GMT off-axis pupil masks (API Gateway HTTP API, payload 2.0, Cognito JWT).

POST /jobs       {"fields": [0, 6, 8, 10], "axes": ["x", "y"], "n_px": 1001}
                 -> 202 {"id", "status"}, a new AWS Batch job
                 -> 200 {"id", "status"}, the same request already ran or is running
GET  /jobs/{id}  -> 200 {"id", "status", "request", ...}
                    once SUCCEEDED: "manifest" and "files" [{"name", "size", "url"}],
                    the urls are presigned for URL_EXPIRY seconds

The id is a hash of the normalized request, so identical requests share one job and
its results: s3://BUCKET/PREFIX/<id>/ holds request.json, the PNG masks, montage.png and
manifest.json (written last by the job).
"""

import datetime
import hashlib
import json
import os
import re

import boto3
from botocore.exceptions import ClientError

BUCKET = os.environ["BUCKET"]
PREFIX = os.environ.get("PREFIX", "off-axis-pupils")
JOB_QUEUE = os.environ["JOB_QUEUE"]
JOB_DEFINITION = os.environ["JOB_DEFINITION"]
MAX_ZENITH_ARCMIN = float(os.environ.get("MAX_ZENITH_ARCMIN", "15"))
MAX_FIELDS = int(os.environ.get("MAX_FIELDS", "16"))
N_PX_MIN, N_PX_MAX = 64, int(os.environ.get("MAX_N_PX", "2049"))
URL_EXPIRY = int(os.environ.get("URL_EXPIRY", "3600"))

batch = boto3.client("batch")
s3 = boto3.client("s3")
ID = re.compile(r"^[0-9a-f]{16}$")
DONE = {"SUCCEEDED", "FAILED"}


class BadRequest(Exception):
    pass


def response(code, body):
    return {
        "statusCode": code,
        "headers": {"content-type": "application/json"},
        "body": json.dumps(body),
    }


def normalize(body):
    """Validates a request and returns its canonical form"""
    if not isinstance(body, dict):
        raise BadRequest("the request must be a JSON object")
    unknown = set(body) - {"fields", "axes", "n_px"}
    if unknown:
        raise BadRequest(f"unknown keys: {sorted(unknown)}")
    fields = body.get("fields", [0, 6, 8, 10])
    axes = body.get("axes", ["x", "y"])
    n_px = body.get("n_px", 1001)
    if not isinstance(fields, list) or not fields:
        raise BadRequest("fields must be a non-empty list of zenith angles [arcmin]")
    zeniths = set()
    for z in fields:
        if isinstance(z, bool) or not isinstance(z, (int, float)):
            raise BadRequest(f"field {z!r} is not a number")
        if not 0 <= z <= MAX_ZENITH_ARCMIN:
            raise BadRequest(f"fields must be in [0,{MAX_ZENITH_ARCMIN:g}] arcmin, found {z}")
        zeniths.add(round(float(z), 2))
    if len(zeniths) > MAX_FIELDS:
        raise BadRequest(f"at most {MAX_FIELDS} fields")
    if not isinstance(axes, list) or not axes or not set(axes) <= {"x", "y"}:
        raise BadRequest('axes must be a non-empty list of "x" and/or "y"')
    if isinstance(n_px, bool) or not isinstance(n_px, int) or not N_PX_MIN <= n_px <= N_PX_MAX:
        raise BadRequest(f"n_px must be an integer in [{N_PX_MIN},{N_PX_MAX}]")
    return {"fields": sorted(zeniths), "axes": sorted(set(axes)), "n_px": n_px}


def request_id(request):
    return hashlib.sha256(json.dumps(request, sort_keys=True).encode()).hexdigest()[:16]


def key(rid, name):
    return f"{PREFIX}/{rid}/{name}"


def get_json(k):
    try:
        return json.loads(s3.get_object(Bucket=BUCKET, Key=k)["Body"].read())
    except ClientError as e:
        if e.response["Error"]["Code"] in ("NoSuchKey", "404"):
            return None
        raise


def job_status(record):
    """The Batch job status, SUCCEEDED as soon as the manifest is written"""
    rid = record["id"]
    manifest = get_json(key(rid, "manifest.json"))
    if manifest is not None:
        return "SUCCEEDED", None, manifest
    jobs = batch.describe_jobs(jobs=[record["batch_job_id"]])["jobs"]
    if not jobs:  # Batch forgets jobs after a few days
        return "FAILED", "the job record expired", None
    job = jobs[0]
    status = job["status"]
    reason = job.get("statusReason")
    if status == "SUCCEEDED":  # but no manifest
        return "FAILED", "the job ended without writing its results", None
    return status, reason, None


def submit(event, user):
    try:
        request = normalize(json.loads(event.get("body") or "{}"))
    except (BadRequest, json.JSONDecodeError) as e:
        return response(400, {"error": str(e)})
    rid = request_id(request)
    record = get_json(key(rid, "request.json"))
    if record is not None:
        status, reason, _ = job_status(record)
        if status != "FAILED":
            return response(200, {"id": rid, "status": status, "request": request})
    job = batch.submit_job(
        jobName=f"off-axis-pupils-{rid}",
        jobQueue=JOB_QUEUE,
        jobDefinition=JOB_DEFINITION,
        parameters={
            "fields": ",".join(f"{z:g}" for z in request["fields"]),
            "axes": ",".join(request["axes"]),
            "n_px": str(request["n_px"]),
            "output": f"s3://{BUCKET}/{PREFIX}/{rid}",
        },
    )
    record = {
        "id": rid,
        "request": request,
        "batch_job_id": job["jobId"],
        "submitted_by": user,
        "submitted_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    }
    s3.put_object(
        Bucket=BUCKET,
        Key=key(rid, "request.json"),
        Body=json.dumps(record).encode(),
        ContentType="application/json",
    )
    print(json.dumps({"submitted": rid, "batch_job_id": job["jobId"], "user": user}))
    return response(202, {"id": rid, "status": "SUBMITTED", "request": request})


def status(rid):
    if not ID.match(rid or ""):
        return response(400, {"error": "invalid job id"})
    record = get_json(key(rid, "request.json"))
    if record is None:
        return response(404, {"error": f"no job {rid}"})
    state, reason, manifest = job_status(record)
    body = {"id": rid, "status": state, "request": record["request"]}
    if reason:
        body["reason"] = reason
    if manifest is not None:
        body["manifest"] = manifest
        files = []
        pages = s3.get_paginator("list_objects_v2").paginate(
            Bucket=BUCKET, Prefix=key(rid, "")
        )
        for page in pages:
            for obj in page.get("Contents", []):
                name = obj["Key"].rsplit("/", 1)[-1]
                if name == "request.json":
                    continue
                url = s3.generate_presigned_url(
                    "get_object",
                    Params={"Bucket": BUCKET, "Key": obj["Key"]},
                    ExpiresIn=URL_EXPIRY,
                )
                files.append({"name": name, "size": obj["Size"], "url": url})
        body["files"] = files
    return response(200, body)


def handler(event, context):
    claims = event["requestContext"].get("authorizer", {}).get("jwt", {}).get("claims", {})
    user = claims.get("email") or claims.get("sub")
    route = event.get("routeKey")
    if route == "POST /jobs":
        return submit(event, user)
    if route == "GET /jobs/{id}":
        return status(event.get("pathParameters", {}).get("id"))
    return response(404, {"error": f"no route {route}"})
