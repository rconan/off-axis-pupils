# GMT off-axis pupils

Binary masks of the GMT exit pupil seen from sources off-axis along x and/or y, ray traced through
M1 and M2 with [crseo](https://github.com/rconan/crseo), computed on an AWS Batch GPU and served by an authenticated HTTP API.
Users only need the CLI and an account, no AWS credentials.

```
off-axis-pupils (CLI) ──HTTPS──▶ API Gateway ──▶ Lambda ──SubmitJob──▶ Batch queue B0Q (g4dn, T4)
        │  Cognito sign-in        JWT authorizer    │                        │ off-axis-pupils-job
        │                                           │◀── manifest.json ──────┤ writes PNGs to
        └──── presigned S3 downloads ◀──────────────┘                        ▼ s3://gmto.im.grim/off-axis-pupils/<id>/
```

The masks are `n_px x n_px` over 25.5m (+x to the right, +y up), one per field, with a montage
showing in red the area lost compared to on-axis and a `manifest.json` with the collecting areas.

> The truss shadow on the center segment is always its on-axis projection,
> only the segment-edge vignetting varies with the field.

## Users

Ask the administrator for an account (you receive a temporary password by email) and the
`configure` settings, then:

```shell
cargo install --git https://github.com/rconan/off-axis-pupils off-axis-pupils
off-axis-pupils configure --api-url https://<api>.execute-api.us-west-2.amazonaws.com --client-id <id>
off-axis-pupils login           # the first time, you choose a new password
off-axis-pupils run --fields 0,6,8,10 --axes x,y --n-px 1001
```
`run` submits the job, waits for it (a GPU instance takes a few minutes to start) and downloads the
results to `pupils/<id>/`. The id is a hash of the request: a request made before returns its
results at once. `submit`, `status <id>` and `fetch <id>` do the steps separately.

Limits: fields in [0,15]arcmin (at most 16), `n_px` in [64,2049].

## Job

The Batch job `off-axis-pupils-job` also runs locally on a CUDA GPU:

```shell
export CUDACXX=/usr/local/cuda/bin/nvcc PATH=/usr/local/cuda/bin:$PATH
GMT_MODES_PATH=~/Dropbox/AWS/CEO/gmtMirrors cargo r -r -p off-axis-pupils-job -- --output pupils/local
```
`--output` is a directory or `s3://<bucket>/<prefix>`. The mirror mode files (`bending modes.ceo`,
`Karhunen-Loeve.ceo`) are read from `GMT_MODES_PATH`, or downloaded from `MODES_URL` when missing:
only the mirror outlines are used, but crseo loads the files.

## Deployment

Requires Docker (with `sudo` here) and the AWS CLI with permissions on Batch, ECR, IAM, Lambda,
API Gateway, Cognito, CloudFormation and S3.

```shell
DOCKER="sudo docker" ./deploy.sh
./add-user.sh someone@example.org
```
`deploy.sh` builds the image (CUDA 12.1, compiled for T4/A10G/L4), pushes it to the ECR repository
`gmto.im/off-axis-pupils` (us-west-2) and deploys the CloudFormation stack `off-axis-pupils`
([infra/template.yaml](infra/template.yaml)):

| Resource | |
|---|---|
| Batch job definition `off-axis-pupils` | 1 GPU, 2 vCPU, 12GB, 30mn timeout, on the existing queue `B0Q` |
| IAM job role | read the two mode files, write `off-axis-pupils/*` |
| Lambda `off-axis-pupils-api` | [lambda/handler.py](lambda/handler.py): validation, Batch submission, presigned URLs |
| HTTP API | `POST /jobs`, `GET /jobs/{id}`, Cognito JWT, throttled to 2 req/s |
| Cognito user pool | invitation only (`add-user.sh`), 1h id tokens, 30 days refresh tokens |

Smoke test of the job alone, written to `s3://gmto.im.grim/off-axis-pupils/manual/`:
```shell
aws batch submit-job --region us-west-2 --job-queue B0Q --job-definition off-axis-pupils --job-name smoke
```

Costs: about $0.10 per new request (≈10mn of g4dn.xlarge, mostly instance start-up), the API and
Lambda are negligible. The compute environment scales to zero and caps at 16 vCPU (4 jobs at once).
The results are not expired automatically: `gmto.im.grim` is a shared bucket, add a lifecycle
rule on `off-axis-pupils/` if needed.

## Tests

```shell
python3 -m pytest lambda/tests      # API handler with S3/Batch stubs
```
